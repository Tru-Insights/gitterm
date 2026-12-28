//! Explicit, resumable download of the one publisher-pinned model.

use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use gitterm_core::dictation::{SpeechModel, SPEECH_MODEL};
use http::{header, Request, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tonic::Status;
use url::Url;
use uuid::Uuid;

use super::{model, ModelState, Service};
use crate::agentd::protocol::v6::{DictationInstallProgress, DictationModel};

const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REDIRECTS: usize = 5;

pub(super) struct Install {
    pub(super) progress: DictationInstallProgress,
    pub(super) cancel: CancellationToken,
}

struct Source {
    pin: SpeechModel,
    #[cfg(test)]
    fixture_url: Option<Url>,
}

impl Source {
    fn accepts(&self, url: &Url) -> bool {
        if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
            return false;
        }
        #[cfg(test)]
        if self.fixture_url.is_some() {
            return url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
        }
        url.scheme() == "https"
    }

    fn redirect(&self, from: &Url, location: &str) -> Result<Url> {
        let url = from.join(location)?;
        if !self.accepts(&url) {
            bail!("Speech model download requires HTTPS");
        }
        Ok(url)
    }
}

impl Service {
    pub(super) async fn install(self: &Arc<Self>, id: String) -> Result<DictationModel, Status> {
        self.start_install(
            id,
            Source {
                pin: SPEECH_MODEL,
                #[cfg(test)]
                fixture_url: None,
            },
        )
        .await
    }

    async fn start_install(
        self: &Arc<Self>,
        id: String,
        source: Source,
    ) -> Result<DictationModel, Status> {
        if id.len() != 36 || Uuid::parse_str(&id).is_err() {
            return Err(Status::invalid_argument(
                "A speech model install UUID is required",
            ));
        }
        let cancel = self.stop.child_token();
        let activity = {
            let mut inner = self.inner.lock().unwrap();
            if inner.install.is_some() {
                return Err(Status::already_exists("A speech model download is active"));
            }
            if !inner.enabled
                || inner.active
                || inner.checking_model
                || !matches!(
                    inner.model,
                    ModelState::Missing(_) | ModelState::Incompatible(_)
                )
            {
                return Err(Status::failed_precondition(
                    "Speech model install is unavailable",
                ));
            }
            let activity = self
                .activity
                .admit_dictation()
                .ok_or_else(|| Status::unavailable("The agent is updating"))?;
            inner.install_error.clear();
            inner.install = Some(Install {
                progress: DictationInstallProgress {
                    total: source.pin.bytes,
                    request_id: id,
                    ..Default::default()
                },
                cancel: cancel.clone(),
            });
            inner.update(&self.changes);
            activity
        };

        let service = self.clone();
        // The job belongs to the agent and can be cancelled from a new owner
        // connection after a window or connection is lost.
        tokio::spawn(async move {
            let mut drain = service.activity.subscribe_task_work();
            let job = download(&service, source, &cancel);
            tokio::pin!(job);
            let result = tokio::select! {
                result = &mut job => result,
                () = async { let _ = drain.wait_for(|state| state.draining).await; } => {
                    cancel.cancel();
                    job.await
                }
            };

            // In case activation got as far as the journal, recover it before
            // admitting another operation on the model files.
            let finishing = service.inner.lock().unwrap().install.as_ref()
                .is_some_and(|install| install.progress.finishing);
            let recovered = if finishing && result.is_err() {
                let service = service.clone();
                Some(
                    tokio::task::spawn_blocking(move || service.prepare_model(None))
                        .await
                        .unwrap_or_else(|error| {
                            ModelState::Incompatible(format!("Speech model recovery failed: {error}"))
                        }),
                )
            } else {
                None
            };
            let mut inner = service.inner.lock().unwrap();
            inner.install = None;
            drop(activity);
            let result = match recovered {
                Some(ModelState::Ready(model)) => Ok(model),
                Some(state) => {
                    inner.model = state;
                    result
                }
                None => result,
            };
            let result = match result {
                Ok(model) => {
                    inner.model = ModelState::Ready(model.clone());
                    Ok(model)
                }
                Err(_) if cancel.is_cancelled() => {
                    Err(Status::cancelled("Speech model download stopped"))
                }
                Err(error) => {
                    eprintln!("Speech model install failed: {error:#}");
                    inner.install_error = "Couldn’t install the speech model. Check your internet connection and free disk space, then retry.".into();
                    Err(Status::unavailable(inner.install_error.clone()))
                }
            };
            inner.update(&service.changes);
            if std::mem::take(&mut inner.refresh_after_work) {
                service.refresh.notify_one();
            }
            result
        })
        .await
        .map_err(|_| Status::internal("Speech model download stopped unexpectedly"))?
    }

    pub(super) fn cancel_install(&self, request_id: &str) -> Result<(), Status> {
        let inner = self.inner.lock().unwrap();
        let install = inner
            .install
            .as_ref()
            .filter(|install| install.progress.request_id == request_id)
            .ok_or_else(|| Status::not_found("That speech model download has ended"))?;
        if install.progress.finishing {
            return Err(Status::failed_precondition(
                "Speech model installation is finishing",
            ));
        }
        install.cancel.cancel();
        Ok(())
    }

    fn download_progress(&self, received: u64) {
        let mut inner = self.inner.lock().unwrap();
        let Some(install) = &mut inner.install else {
            return;
        };
        let progress = &mut install.progress;
        if received * 100 / progress.total != progress.received * 100 / progress.total {
            progress.received = received;
            inner.update(&self.changes);
        }
    }

    fn begin_activation(&self, cancel: &CancellationToken) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if cancel.is_cancelled() {
            bail!("Speech model download stopped");
        }
        inner.install.as_mut().unwrap().progress.finishing = true;
        inner.update(&self.changes);
        Ok(())
    }
}

async fn download(
    service: &Arc<Service>,
    source: Source,
    cancel: &CancellationToken,
) -> Result<DictationModel> {
    let dir = service.root.join("models");
    let staged = dir.join(model::DOWNLOAD_STAGE);
    let total = source.pin.bytes;
    let setup = {
        let dir = dir.clone();
        let staged = staged.clone();
        tokio::task::spawn_blocking(move || {
            model::private_directory(&dir)?;
            let before = model::install_destination(&dir)?;
            let file = model::open_staging(&staged)?;
            let mut received = file.metadata()?.len();
            if received > total {
                file.set_len(0)?;
                received = 0;
            }
            Ok::<_, anyhow::Error>((before, file, received))
        })
    };
    let (before, mut file, received) = setup.await??;
    service.download_progress(received);
    if received < total {
        file = receive(service, &source, file, received, cancel).await?;
    }
    let service = service.clone();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        if cancel.is_cancelled() {
            bail!("Speech model download stopped");
        }
        let verified = model::verify_download(
            &mut file,
            &staged,
            &source.pin,
            service.backend.as_ref(),
            &cancel,
        )?;
        service.begin_activation(&cancel)?;
        model::publish_download(&dir, &verified, before, &source.pin)
    })
    .await?
}

async fn receive(
    service: &Service,
    source: &Source,
    file: std::fs::File,
    mut received: u64,
    cancel: &CancellationToken,
) -> Result<std::fs::File> {
    let mut file = tokio::fs::File::from_std(file);
    let total = source.pin.bytes;
    let connector = connector().await?;
    let client = Client::builder(TokioExecutor::new()).build(connector);
    let response = response(&client, source, received, cancel).await?;
    if response.headers().contains_key(header::CONTENT_ENCODING) {
        bail!("Unexpected encoding in speech model response");
    }

    let offset = match response.status() {
        StatusCode::OK => {
            if response.headers().contains_key(header::CONTENT_RANGE) {
                bail!("Unexpected range in full speech model response");
            }
            0
        }
        StatusCode::PARTIAL_CONTENT
            if received != 0
                && response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| {
                        value == format!("bytes {received}-{}/{total}", total - 1)
                    }) =>
        {
            received
        }
        status => bail!("Unexpected speech model download response ({status})"),
    };
    if let Some(length) = response.headers().get(header::CONTENT_LENGTH) {
        if length.to_str().ok().and_then(|length| length.parse().ok()) != Some(total - offset) {
            bail!("The speech model response does not match the pinned size");
        }
    }
    if offset != received {
        file.set_len(0).await?;
        received = offset;
        service.download_progress(received);
    }
    file.seek(std::io::SeekFrom::Start(received)).await?;
    let mut body = response.into_body();
    let transfer = async {
        while let Some(frame) = io_step(cancel, body.frame()).await? {
            let frame = frame.context("Read the speech model response body")?;
            if let Ok(data) = frame.into_data() {
                let next = received + data.len() as u64;
                if next > total {
                    file.set_len(0).await?;
                    bail!("The speech model download exceeds the pinned size");
                }
                file.write_all(&data).await?;
                received = next;
                service.download_progress(received);
            }
        }
        if received != total {
            bail!("The speech model response ended early");
        }
        Ok(())
    }
    .await;
    // Complete any buffered write before releasing the staging slot, even
    // when the network read was cancelled. The next click uses file length.
    file.flush().await?;
    transfer?;
    Ok(file.into_std().await)
}

async fn connector() -> Result<HttpsConnector<HttpConnector>> {
    tokio::task::spawn_blocking(|| {
        let builder = HttpsConnectorBuilder::new().with_native_roots()?;
        #[cfg(not(test))]
        let builder = builder.https_only();
        #[cfg(test)]
        let builder = builder.https_or_http();
        Ok(builder.enable_http1().build())
    })
    .await?
}

async fn response(
    client: &Client<HttpsConnector<HttpConnector>, Empty<hyper1::body::Bytes>>,
    source: &Source,
    received: u64,
    cancel: &CancellationToken,
) -> Result<http::Response<hyper1::body::Incoming>> {
    let mut url = Url::parse(source.pin.url)?;
    #[cfg(test)]
    if let Some(fixture_url) = &source.fixture_url {
        url = fixture_url.clone();
    }
    for hop in 0..=MAX_REDIRECTS {
        if !source.accepts(&url) {
            bail!("Speech model download requires HTTPS");
        }
        url.set_fragment(None);
        let mut request = Request::get(url.as_str())
            .header(header::USER_AGENT, "GitTerm")
            .header(header::ACCEPT_ENCODING, "identity");
        if received != 0 {
            request = request.header(header::RANGE, format!("bytes={received}-"));
        }
        let reply = io_step(cancel, client.request(request.body(Empty::new())?))
            .await?
            .context("Connect to the speech model download host")?;
        if !matches!(reply.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(reply);
        }
        if hop == MAX_REDIRECTS {
            break;
        }
        let location = reply
            .headers()
            .get(header::LOCATION)
            .context("Missing speech model redirect location")?
            .to_str()?;
        url = source.redirect(&url, location)?;
    }
    bail!("Too many speech model redirects")
}

async fn io_step<T>(cancel: &CancellationToken, operation: impl Future<Output = T>) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Speech model download stopped"),
        result = tokio::time::timeout(IO_TIMEOUT, operation) => {
            result.context("Speech model download timed out")
        }
    }
}

#[cfg(test)]
mod tests;
