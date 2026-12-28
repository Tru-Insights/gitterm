//! Local GPUI occupancy follows the health response stream's lifetime.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use gitterm_core::remote::{
    lifecycle::GPUI_ALREADY_RUNNING,
    metadata::{GPUI_INSTANCE, GPUI_ROOT, LOCAL_DESKTOP_PID},
};
use tonic::{metadata::MetadataMap, Status};
use uuid::Uuid;

#[derive(Clone, Default)]
pub(super) struct Claims(Arc<Mutex<HashMap<String, Holder>>>);

struct Holder {
    instance: Uuid,
    pid: libc::pid_t,
    stream: Uuid,
}

impl Claims {
    #[allow(clippy::result_large_err)]
    pub(super) fn check(&self, metadata: &MetadataMap) -> Result<(), Status> {
        let Some((root, instance, _)) = identity(metadata)? else {
            return Ok(());
        };
        check_holder(self.0.lock().unwrap().get(root), instance)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn claim(&self, metadata: &MetadataMap) -> Result<Option<Guard>, Status> {
        let Some((root, instance, pid)) = identity(metadata)? else {
            return Ok(None);
        };
        let mut claims = self.0.lock().unwrap();
        check_holder(claims.get(root), instance)?;
        let stream = Uuid::new_v4();
        claims.insert(
            root.into(),
            Holder {
                instance,
                pid,
                stream,
            },
        );
        Ok(Some(Guard {
            claims: self.clone(),
            root: root.into(),
            stream,
        }))
    }
}

#[allow(clippy::result_large_err)]
fn identity(metadata: &MetadataMap) -> Result<Option<(&str, Uuid, libc::pid_t)>, Status> {
    let Some(value) = metadata.get(GPUI_INSTANCE) else {
        return Ok(None);
    };
    let invalid = || Status::invalid_argument("Invalid GitTerm instance metadata");
    let instance = value
        .to_str()
        .ok()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(invalid)?;
    let pid = metadata
        .get(LOCAL_DESKTOP_PID)
        .and_then(|pid| pid.to_str().ok())
        .and_then(|pid| pid.parse().ok())
        .filter(|pid| *pid > 0)
        .ok_or_else(invalid)?;
    let root = metadata
        .get(GPUI_ROOT)
        .and_then(|root| root.to_str().ok())
        .filter(|root| *root == "live" || root.starts_with("preview:"))
        .ok_or_else(invalid)?;
    Ok(Some((root, instance, pid)))
}

#[allow(clippy::result_large_err)]
fn check_holder(holder: Option<&Holder>, instance: Uuid) -> Result<(), Status> {
    if let Some(holder) = holder.filter(|holder| holder.instance != instance) {
        // Signal zero observes process existence without signalling it. Keep
        // the incumbent if the process exists or the OS denies the probe.
        if unsafe { libc::kill(holder.pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        {
            return Err(Status::with_details(
                tonic::Code::FailedPrecondition,
                GPUI_ALREADY_RUNNING,
                holder.pid.to_string().into(),
            ));
        }
    }
    Ok(())
}

pub(super) struct Guard {
    claims: Claims,
    root: String,
    stream: Uuid,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut claims = self.claims.0.lock().unwrap();
        if claims
            .get(&self.root)
            .is_some_and(|holder| holder.stream == self.stream)
        {
            claims.remove(&self.root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentd::{
        local_owner_server::LocalOwnerConnection,
        protocol::v6::{lifecycle_server::Lifecycle, WatchHealthRequest},
        server::GitTermAgentService,
        stage4::floor::Stage4Floor,
    };
    use futures_util::{FutureExt, StreamExt};
    use std::time::Duration;

    fn headers(request: &mut tonic::Request<WatchHealthRequest>, instance: Uuid) {
        let map = request.metadata_mut();
        map.insert(GPUI_INSTANCE, instance.to_string().parse().unwrap());
        map.insert(GPUI_ROOT, "live".parse().unwrap());
        map.insert(
            LOCAL_DESKTOP_PID,
            std::process::id().to_string().parse().unwrap(),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gpui_claim_stays_parked_while_health_is_idle() {
        let root = tempfile::tempdir().unwrap();
        let service = GitTermAgentService::new("fixture".into())
            .with_health(root.path())
            .with_stage4_floor(Stage4Floor::load(root.path()).with_stage9());
        let peer = "127.0.0.1:10000".parse().unwrap();
        let health = service.health_service(Some(peer), false).unwrap();
        let mut request = tonic::Request::new(WatchHealthRequest {});
        let instance = Uuid::new_v4();
        headers(&mut request, instance);
        request.extensions_mut().insert(LocalOwnerConnection {
            peer,
            stores: Arc::default(),
        });
        let mut stream = health.watch(request).await.unwrap().into_inner();
        stream.next().await.unwrap().unwrap();
        let started = tokio::time::Instant::now();
        for _ in 0..60 {
            assert!(stream.next().now_or_never().is_none());
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        let floor = service.stage4_floor().unwrap();
        assert_eq!(floor.gpui_claims.0.lock().unwrap().len(), 1);
        drop(stream);
        assert!(floor.gpui_claims.0.lock().unwrap().is_empty());
    }
}
