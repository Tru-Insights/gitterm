use super::*;
use crate::agentd::dictation::{tests::Fake, Backend, InferenceError};
use crate::agentd::protocol::v6::DictationState;
use gitterm_core::dictation::InferenceHooks;
use hyper::{
    service::{make_service_fn, service_fn},
    Body, Server,
};
use std::{
    convert::Infallible,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};
use tokio::sync::mpsc;

const BYTES: u64 = 10_000_000;
const PARTIAL: usize = 1_000_000;
const MATCH: &str = "a6c21cbd30c1bd4c4d9d759a442652881ca08d883e0c0f73761dfe472b49b323";

fn bytes() -> Vec<u8> {
    let mut model = [0x67676d6cu32, 51864, 1500, 512, 8, 6, 448, 512, 8, 6, 80, 1]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    model.resize(BYTES as usize, 0);
    model
}

struct Fixture {
    url: Url,
    requests: mpsc::UnboundedReceiver<Option<String>>,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn serve(stall: bool) -> Self {
        let (send, requests) = mpsc::unbounded_channel();
        let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        endpoint.set_nonblocking(true).unwrap();
        let url = Url::parse(&format!(
            "http://{}/redirect",
            endpoint.local_addr().unwrap()
        ))
        .unwrap();
        let model = Arc::new(bytes());
        let service = make_service_fn(move |_| {
            let (send, model) = (send.clone(), model.clone());
            async move {
                Ok::<_, Infallible>(service_fn(move |request: hyper::Request<Body>| {
                    let (send, model) = (send.clone(), model.clone());
                    async move {
                        assert_eq!(request.headers()["user-agent"], "GitTerm");
                        assert_eq!(request.headers()["accept-encoding"], "identity");
                        assert!(!request.headers().contains_key("referer"));
                        assert!(!request.headers().contains_key("authorization"));
                        let mut reply = hyper::Response::builder();
                        if request.uri().path() == "/redirect" {
                            return Ok::<_, Infallible>(
                                reply
                                    .status(307)
                                    .header("location", "/artifact")
                                    .body(Body::empty())
                                    .unwrap(),
                            );
                        }
                        assert_eq!(request.uri().path(), "/artifact");
                        let range = request
                            .headers()
                            .get("range")
                            .map(|value| value.to_str().unwrap().to_owned());
                        send.send(range.clone()).unwrap();
                        let offset = if let Some(range) = range {
                            let offset = range
                                .strip_prefix("bytes=")
                                .unwrap()
                                .trim_end_matches('-')
                                .parse::<usize>()
                                .unwrap();
                            reply = reply.status(206).header(
                                "content-range",
                                format!("bytes {offset}-{}/{BYTES}", BYTES - 1),
                            );
                            offset
                        } else {
                            0
                        };
                        let body = if stall {
                            let (mut send, body) = Body::channel();
                            tokio::spawn(async move {
                                let _ =
                                    send.send_data(model[offset..PARTIAL].to_vec().into()).await;
                                // Hold the connection open until the client cancels.
                                let _ = std::future::poll_fn(|cx| send.poll_ready(cx)).await;
                                std::future::pending::<()>().await;
                                drop(send);
                            });
                            body
                        } else {
                            Body::from(model[offset..].to_vec())
                        };
                        Ok(reply
                            .header("content-length", BYTES - offset as u64)
                            .body(body)
                            .unwrap())
                    }
                }))
            }
        });
        let server = tokio::spawn(async move {
            Server::from_tcp(endpoint)
                .unwrap()
                .serve(service)
                .await
                .unwrap();
        });
        Self {
            url,
            requests,
            server,
        }
    }

    fn source(&self, sha256: &'static str) -> Source {
        Source {
            pin: SpeechModel {
                url: SPEECH_MODEL.url,
                bytes: BYTES,
                sha256,
            },
            fixture_url: Some(self.url.clone()),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn missing(root: &Path, fake: Arc<Fake>) -> Arc<Service> {
    let service = Service::with_backend(
        root.into(),
        Default::default(),
        CancellationToken::new(),
        fake,
    );
    service.set_model(ModelState::Missing("fixture model absent".into()));
    service
}

#[tokio::test]
async fn install_refuses_digest_mismatch() {
    let fixture = Fixture::serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(Fake::default());
    let service = missing(root.path(), fake.clone());
    let error = service
        .start_install(Uuid::new_v4().to_string(), fixture.source("unexpected"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert_eq!(fake.verified.load(Ordering::SeqCst), 0);
    let dir = root.path().join("models");
    assert!(!dir.join(model::FILE_NAME).exists());
    assert!(!dir.join(model::DOWNLOAD_STAGE).exists());
    assert!(!service.watch().0.install_error.is_empty());
}

#[tokio::test]
async fn install_resumes_partial() {
    let mut fixture = Fixture::serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("models");
    model::private_directory(&dir).unwrap();
    let path = dir.join(model::DOWNLOAD_STAGE);
    model::open_staging(&path)
        .unwrap()
        .write_all(&bytes()[..PARTIAL])
        .unwrap();
    let fake = Arc::new(Fake::default());
    let service = missing(root.path(), fake.clone());
    assert!(!path.with_file_name(model::FILE_NAME).exists());
    let receipt = service
        .start_install(Uuid::new_v4().to_string(), fixture.source(MATCH))
        .await
        .unwrap();
    assert_eq!(
        fixture.requests.try_recv().unwrap().unwrap(),
        format!("bytes={PARTIAL}-")
    );
    assert_eq!(receipt.sha256, MATCH);
    assert_eq!(receipt.bytes, BYTES);
    assert_eq!(fake.verified.load(Ordering::SeqCst), 1);
    assert!(model::open_verified(root.path()).is_ok());
    assert!(!path.exists());
    assert_eq!(service.watch().0.state(), DictationState::Ready);
    assert!(matches!(service.prepare_model(None), ModelState::Ready(_)));
    assert_eq!(fake.verified.load(Ordering::SeqCst), 1);
}

async fn start_partial(
    service: &Arc<Service>,
    id: &str,
    fixture: &Fixture,
) -> tokio::task::JoinHandle<Result<DictationModel, Status>> {
    let (_, mut watch) = service.watch();
    let job = tokio::spawn({
        let service = service.clone();
        let id = id.to_owned();
        let source = fixture.source(MATCH);
        async move { service.start_install(id, source).await }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = watch.recv().await.unwrap();
            if status
                .install
                .is_some_and(|install| install.received >= PARTIAL as u64)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    job
}

#[tokio::test]
async fn install_cancel_leaves_inactive() {
    let fixture = Fixture::serve(true).await;
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("models");
    model::private_directory(&dir).unwrap();
    let destination = dir.join(model::FILE_NAME);
    fs::write(&destination, b"previous owner placement").unwrap();
    let fake = Arc::new(Fake::default());
    let service = missing(root.path(), fake.clone());
    service.set_model(ModelState::Incompatible("fixture placement refused".into()));
    let id = Uuid::new_v4().to_string();
    let job = start_partial(&service, &id, &fixture).await;
    assert_eq!(
        service
            .start_install(Uuid::new_v4().to_string(), fixture.source(MATCH))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::AlreadyExists
    );
    assert_eq!(
        service.cancel_install("wrong-request").unwrap_err().code(),
        tonic::Code::NotFound
    );
    service.cancel_install(&id).unwrap();
    assert_eq!(
        job.await.unwrap().unwrap_err().code(),
        tonic::Code::Cancelled
    );
    assert_eq!(fs::read(&destination).unwrap(), b"previous owner placement");
    assert_eq!(
        fs::metadata(dir.join(model::DOWNLOAD_STAGE)).unwrap().len(),
        PARTIAL as u64
    );
    let status = service.watch().0;
    assert_eq!(status.state(), DictationState::ModelIncompatible);
    assert!(status.install_error.is_empty());
    assert_eq!(fake.verified.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn update_now_stops_download_and_next_install_resumes() {
    let fixture = Fixture::serve(true).await;
    let root = tempfile::tempdir().unwrap();
    let service = missing(root.path(), Arc::new(Fake::default()));
    let id = Uuid::new_v4().to_string();
    let job = start_partial(&service, &id, &fixture).await;
    assert!(!service.activity.close_for_update(false));
    assert!(service.activity.close_for_update(true));
    let error = tokio::time::timeout(Duration::from_secs(10), job)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Cancelled);
    let status = service.watch().0;
    assert_eq!(status.state(), DictationState::ModelMissing);
    assert!(status.install.is_none());
    assert!(status.install_error.is_empty());
    assert_eq!(service.activity.current().dictations, 0);

    // Recreate the service as the replacement agent would, using the same staging file.
    let mut resumed = Fixture::serve(false).await;
    let replacement = missing(root.path(), Arc::new(Fake::default()));
    let model = replacement
        .start_install(Uuid::new_v4().to_string(), resumed.source(MATCH))
        .await
        .unwrap();
    assert_eq!(
        resumed.requests.try_recv().unwrap().unwrap(),
        format!("bytes={PARTIAL}-")
    );
    assert_eq!(model.sha256, MATCH);
    assert_eq!(replacement.watch().0.state(), DictationState::Ready);
}

#[tokio::test]
async fn refused_activation_reports_recovered_model_state() {
    struct OwnerPlacement(PathBuf);

    impl Backend for OwnerPlacement {
        fn verify_model(&self, path: &Path) -> Result<(), String> {
            if path.starts_with("/dev/fd") {
                fs::write(&self.0, bytes()).unwrap();
                Ok(())
            } else {
                Err("fixture refuses the new owner placement".into())
            }
        }

        fn transcribe(
            &self,
            _: &Path,
            _: &[f32],
            _: InferenceHooks<'_>,
        ) -> Result<String, InferenceError> {
            unreachable!()
        }
    }

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("models");
    model::private_directory(&dir).unwrap();
    model::open_staging(&dir.join(model::DOWNLOAD_STAGE))
        .unwrap()
        .write_all(&bytes())
        .unwrap();
    let destination = dir.join(model::FILE_NAME);
    let service = Service::with_backend(
        root.path().into(),
        Default::default(),
        CancellationToken::new(),
        Arc::new(OwnerPlacement(destination.clone())),
    );
    service.set_model(ModelState::Missing("fixture model absent".into()));
    let source = Source {
        pin: SpeechModel {
            bytes: BYTES,
            sha256: MATCH,
            ..SPEECH_MODEL
        },
        fixture_url: None,
    };
    let error = service
        .start_install(Uuid::new_v4().to_string(), source)
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Unavailable);
    let status = service.watch().0;
    assert_eq!(status.state(), DictationState::ModelIncompatible);
    assert!(status
        .detail
        .contains("fixture refuses the new owner placement"));
    assert!(status.install.is_none());
    assert_eq!(fs::read(destination).unwrap(), bytes());
}

#[test]
fn install_source_rejects_http_and_url_credentials() {
    let source = Source {
        pin: SPEECH_MODEL,
        fixture_url: None,
    };
    assert!(source.accepts(&Url::parse(SPEECH_MODEL.url).unwrap()));
    assert!(source.accepts(&Url::parse("https://storage.example/model").unwrap()));
    for url in [
        "http://storage.example/model",
        "https://name@storage.example/model",
        "file:///model",
    ] {
        assert!(!source.accepts(&Url::parse(url).unwrap()));
    }
}

#[test]
fn publisher_redirect_cannot_downgrade_to_http() {
    let source = Source {
        pin: SPEECH_MODEL,
        fixture_url: None,
    };
    let url = Url::parse("https://storage.example/download").unwrap();
    assert_eq!(
        source.redirect(&url, "/artifact").unwrap().path(),
        "/artifact"
    );
    assert!(source
        .redirect(&url, "http://storage.example/artifact")
        .is_err());
}
