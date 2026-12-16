//! The local principal of a Stage 4 request (plan §3.2): the caller proved
//! the owner token on the local-owner listener, and may also present a
//! verified desktop device proof. Admission itself is device identity
//! part 1; this only reads its results.

use std::sync::Arc;

use gitterm_core::remote::local_owner::DEVICE_METADATA;
use tonic::{Request, Status};

use crate::agentd::device_identity::{DesktopIdentity, DeviceContext, OwnerProof};
use crate::agentd::local_owner_server::owner_proof;

pub struct LocalPrincipal {
    pub owner: OwnerProof,
    pub device: Option<DeviceContext>,
}

// Tonic handlers return Status by value.
#[allow(clippy::result_large_err)]
impl LocalPrincipal {
    /// `Ok(None)` when the request did not come over the local-owner
    /// listener. A device proof that is present but does not verify is an
    /// error, never a downgrade to owner-only.
    pub async fn extract<T>(
        request: &Request<T>,
        identity: Option<&Arc<DesktopIdentity>>,
    ) -> Result<Option<Self>, Status> {
        let Some(owner) = owner_proof(request) else {
            return Ok(None);
        };
        let Some(proof) = request.metadata().get(DEVICE_METADATA) else {
            return Ok(Some(Self {
                owner,
                device: None,
            }));
        };
        let proof = proof
            .to_str()
            .map_err(|_| Status::unauthenticated("device proof is not ASCII"))?
            .to_owned();
        let identity = identity
            .cloned()
            .ok_or_else(|| Status::unavailable("desktop identity is unavailable"))?;
        let device = tokio::task::spawn_blocking(move || identity.authenticate(Some(&proof)))
            .await
            .map_err(|error| Status::internal(format!("desktop identity task: {error}")))??;
        Ok(Some(Self {
            owner,
            device: Some(device),
        }))
    }

    /// The verified device, required for view and settings operations.
    pub fn device(&self) -> Result<&DeviceContext, Status> {
        self.device
            .as_ref()
            .ok_or_else(|| Status::permission_denied("a verified desktop device is required"))
    }
}
