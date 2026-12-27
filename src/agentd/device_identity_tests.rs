//! Device identity part 1 regressions (design: regression tests 1-3 for
//! admission, plus the old-client contract). Each denial has a positive
//! control on the same agent so a missing route cannot pass.

use super::*;
use crate::agentd::protocol::v6::desktop_identity_client::DesktopIdentityClient;
use crate::agentd::protocol::v6::git_term_agent_client::GitTermAgentClient;
use crate::agentd::protocol::v6::{
    BrowserUiRequest, EnrollDeviceRequest, HandshakeRequest, InitializeInstallationRequest,
    ListRecoverableDevicesRequest, RebindDeviceRequest, RevokeDeviceRequest, RotateDeviceRequest,
    WatchDeviceRequest,
};
use crate::agentd::server::{GitTermAgentService, PROTOCOL_VERSION};
use gitterm_core::remote::local_owner::{
    self, device_proof, DESKTOP_IDENTITY_CAPABILITY, DESKTOP_IDENTITY_SETUP_CAPABILITY,
    DEVICE_METADATA,
};
use std::net::SocketAddr;
use tonic::transport::Channel;
use tonic::Request;

const TOKEN: &str = "owner-token-fixture-0123456789";

fn owner() -> OwnerProof {
    OwnerProof::from_local_owner_connection()
}

fn identity(root: &Path, os: &Arc<MemoryBinding>) -> Arc<DesktopIdentity> {
    DesktopIdentity::new(root, os.clone() as Arc<dyn OsBinding>)
}

/// Re-checks an unavailable store at once; retries a failed revoke save
/// after `revoke_retry`.
fn identity_with(
    root: &Path,
    os: &Arc<MemoryBinding>,
    revoke_retry: std::time::Duration,
) -> Arc<DesktopIdentity> {
    DesktopIdentity::with_retries(
        root,
        os.clone() as Arc<dyn OsBinding>,
        std::time::Duration::ZERO,
        revoke_retry,
    )
}

const NO_BACKGROUND_RETRY: std::time::Duration = std::time::Duration::from_secs(3600);

fn reads(os: &MemoryBinding) -> usize {
    os.reads.load(std::sync::atomic::Ordering::SeqCst)
}

fn installation(identity: &DesktopIdentity) -> String {
    match identity.status() {
        InstallationStatus::Verified(id) => id,
        other => panic!("installation not verified: {other:?}"),
    }
}

fn enroll(identity: &DesktopIdentity, request: &str, secret: [u8; 32]) -> DeviceReceipt {
    identity
        .enroll(&owner(), request, &secret, "laptop")
        .unwrap()
}

fn proof(receipt: &DeviceReceipt, secret: [u8; 32]) -> String {
    device_proof(&receipt.device_id, &secret)
}

#[test]
fn lost_enrollment_reply_retried_with_same_request_gets_the_same_receipt() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let first = enroll(&identity, "req-1", [1; 32]);
    assert_eq!(first.generation, 1);
    assert_eq!(first.installation_id, installation(&identity));
    // The reply was lost: the same request and secret return the same ID.
    assert_eq!(enroll(&identity, "req-1", [1; 32]), first);
    // After a restart too (receipts are durable).
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert_eq!(enroll(&restarted, "req-1", [1; 32]), first);
    // Without the pending secret the retry learns nothing.
    let status = restarted
        .enroll(&owner(), "req-1", &[2; 32], "laptop")
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::AlreadyExists);
    // A second device is a separate request and a separate ID.
    let second = enroll(&restarted, "req-2", [2; 32]);
    assert_ne!(second.device_id, first.device_id);
    // A duplicate credential is refused.
    let status = restarted
        .enroll(&owner(), "req-3", &[2; 32], "")
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::AlreadyExists);
    // Revocation is rechecked before any receipt is returned.
    restarted
        .revoke(&owner(), Some(&proof(&second, [2; 32])), &first.device_id)
        .unwrap();
    let status = restarted
        .enroll(&owner(), "req-1", &[1; 32], "laptop")
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
}

#[test]
fn device_proofs_select_only_their_own_record() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let a = enroll(&identity, "a", [1; 32]);
    let b = enroll(&identity, "b", [2; 32]);
    assert_eq!(
        identity
            .authenticate(Some(&proof(&a, [1; 32])))
            .unwrap()
            .device_id,
        a.device_id
    );
    for bad in [
        None,
        Some(a.device_id.clone()),                  // a bare ID
        Some(device_proof(&a.device_id, &[2; 32])), // another device's secret
        Some(device_proof(&b.device_id, &[1; 32])), // a cross-device selector
        Some(format!("Bearer {TOKEN}")),            // the owner/shared bearer
    ] {
        let status = identity.authenticate(bad.as_deref()).unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated, "{bad:?}");
    }
}

#[test]
fn revoked_device_is_refused_and_stays_refused_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let admin = enroll(&identity, "admin", [9; 32]);
    let target = enroll(&identity, "target", [1; 32]);
    let target_proof = proof(&target, [1; 32]);
    let (_, mut signal) = identity.watch(Some(&target_proof)).unwrap();
    assert!(identity
        .revoke(&owner(), Some(&proof(&admin, [9; 32])), &target.device_id)
        .unwrap());
    // Its open stream sees the revocation, and its next request is refused.
    assert!(signal.has_changed().unwrap());
    assert!(signal.borrow_and_update().revoked);
    assert_eq!(
        identity
            .authenticate(Some(&target_proof))
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    assert!(identity.watch(Some(&target_proof)).is_err());
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert!(restarted.authenticate(Some(&target_proof)).is_err());
    // Positive control: the other device still works.
    assert!(restarted
        .authenticate(Some(&proof(&admin, [9; 32])))
        .is_ok());
    // Revoke needs a device proof as well as the owner proof.
    let status = restarted
        .revoke(&owner(), None, &admin.device_id)
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
}

#[test]
fn failed_durable_revoke_denies_now_and_is_retried_until_saved() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let admin = enroll(&identity, "admin", [9; 32]);
    let target = enroll(&identity, "target", [1; 32]);
    let admin_proof = proof(&admin, [9; 32]);
    identity.set_fail_writes(true);
    let status = identity
        .revoke(&owner(), Some(&admin_proof), &target.device_id)
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert!(status.message().contains("revoke it again"));
    // Denied in the running service at once.
    assert!(identity
        .authenticate(Some(&proof(&target, [1; 32])))
        .is_err());
    // Not yet durable: a restart now would forget it.
    let unsaved = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert!(unsaved.authenticate(Some(&proof(&target, [1; 32]))).is_ok());
    // A retry while storage still fails keeps reporting it.
    assert!(identity
        .revoke(&owner(), Some(&admin_proof), &target.device_id)
        .is_err());
    identity.set_fail_writes(false);
    assert!(identity
        .revoke(&owner(), Some(&admin_proof), &target.device_id)
        .unwrap());
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert!(restarted
        .authenticate(Some(&proof(&target, [1; 32])))
        .is_err());
    // Already durable: a further revoke is a no-op.
    assert!(!restarted
        .revoke(&owner(), Some(&admin_proof), &target.device_id)
        .unwrap());
}

#[test]
fn only_device_revoking_itself_can_retry_a_failed_save() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity_with(root.path(), &os, NO_BACKGROUND_RETRY);
    let only = enroll(&identity, "only", [1; 32]);
    let own = proof(&only, [1; 32]);
    identity.set_fail_writes(true);
    let status = identity
        .revoke(&owner(), Some(&own), &only.device_id)
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert!(identity.authenticate(Some(&own)).is_err());
    // Its own retry is accepted (no other device exists to send one), and
    // reports the save still failing.
    assert_eq!(
        identity
            .revoke(&owner(), Some(&own), &only.device_id)
            .unwrap_err()
            .code(),
        tonic::Code::Unavailable
    );
    // A wrong secret for the same ID is still refused.
    assert_eq!(
        identity
            .revoke(
                &owner(),
                Some(&device_proof(&only.device_id, &[2; 32])),
                &only.device_id
            )
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    identity.set_fail_writes(false);
    assert!(identity
        .revoke(&owner(), Some(&own), &only.device_id)
        .unwrap());
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert!(restarted.authenticate(Some(&own)).is_err());
    // Once saved, the revoked device is just denied.
    assert_eq!(
        restarted
            .revoke(&owner(), Some(&own), &only.device_id)
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
}

#[test]
fn failed_revoke_save_is_retried_in_the_background_until_saved() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity_with(root.path(), &os, std::time::Duration::from_millis(10));
    let only = enroll(&identity, "only", [1; 32]);
    let own = proof(&only, [1; 32]);
    identity.set_fail_writes(true);
    assert!(identity
        .revoke(&owner(), Some(&own), &only.device_id)
        .is_err());
    std::thread::sleep(std::time::Duration::from_millis(50));
    let unsaved = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert!(unsaved.authenticate(Some(&own)).is_ok());
    identity.set_fail_writes(false);
    // Nobody calls again: the agent saves it by itself.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
        if restarted.authenticate(Some(&own)).is_err() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "revocation never saved"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(identity.authenticate(Some(&own)).is_err());
}

#[test]
fn enrollment_replay_after_rotation_returns_no_receipt() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let device = enroll(&identity, "enroll", [1; 32]);
    // Positive control: before rotation the replay returns the receipt.
    assert_eq!(enroll(&identity, "enroll", [1; 32]), device);
    identity
        .rotate(Some(&proof(&device, [1; 32])), "rot", &[2; 32])
        .unwrap();
    let status = identity
        .enroll(&owner(), "enroll", &[1; 32], "laptop")
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
}

#[test]
fn rebind_refuses_records_that_are_not_local_desktops() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let installation_id = installation(&identity);
    let device = enroll(&identity, "enroll", [1; 32]);
    let path = root.path().join(DEVICES_FILE);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["devices"][0]["kind"] = serde_json::json!("phone");
    let quarantined = |id: &str, kind: &str| {
        serde_json::json!({
            "id": id, "kind": kind, "label": "", "created_unix_secs": 1,
            "source_installation": "old", "quarantined_unix_secs": 1
        })
    };
    value["quarantined"] = serde_json::json!([
        quarantined("q-phone", "phone"),
        quarantined("q-desk", LOCAL_DESKTOP)
    ]);
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert_eq!(installation(&restarted), installation_id);
    for (id, generation) in [(device.device_id.as_str(), 1), ("q-phone", 0)] {
        let status = restarted
            .rebind(&owner(), id, id, generation, &[3; 32], "")
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::FailedPrecondition, "{id}");
    }
    // Positive control: a quarantined local desktop is rebindable.
    assert!(restarted
        .rebind(&owner(), "ok", "q-desk", 0, &[4; 32], "")
        .is_ok());
}

#[test]
fn revoked_records_are_bounded_to_the_newest() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let keeper = enroll(&identity, "keeper", [1; 32]);
    let keeper_proof = proof(&keeper, [1; 32]);
    let mut revoked = Vec::new();
    for i in 0..(MAX_REVOKED + 6) {
        let secret = [(i + 10) as u8; 32];
        let device = enroll(&identity, &format!("d{i}"), secret);
        assert!(identity
            .revoke(&owner(), Some(&keeper_proof), &device.device_id)
            .unwrap());
        revoked.push(device);
    }
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join(DEVICES_FILE)).unwrap()).unwrap();
    let ids: Vec<&str> = saved["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), MAX_REVOKED + 1);
    assert!(ids.contains(&keeper.device_id.as_str()));
    assert!(ids.contains(&revoked.last().unwrap().device_id.as_str()));
    assert!(!ids.contains(&revoked[0].device_id.as_str()));
    // A pruned record's enrollment replay still says no.
    assert_eq!(
        identity
            .enroll(&owner(), "d0", &[10; 32], "laptop")
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
}

#[test]
fn bindings_ignore_the_device_number() {
    assert_eq!(
        without_device_number("volume=ab;dir=16777220:42:1700000000"),
        "volume=ab;dir=42:1700000000"
    );
    assert_eq!(
        without_device_number("volume=ab;dir=42:1700000000"),
        "volume=ab;dir=42:1700000000"
    );
    assert_eq!(without_device_number("dir=42"), "dir=42");
}

/// A binding written by round 1 (with st_dev) still verifies; another
/// directory still does not.
#[cfg(target_os = "macos")]
#[test]
fn legacy_binding_with_a_device_number_still_verifies() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let id = installation(&identity);
    let device = enroll(&identity, "enroll", [1; 32]);
    let rewrite = |change: &dyn Fn(&str) -> String| {
        let mut items = os.items.lock().unwrap();
        let mut value: BindingValue = serde_json::from_slice(&items[&id]).unwrap();
        value.root = change(&value.root);
        items.insert(id.clone(), serde_json::to_vec(&value).unwrap());
    };
    rewrite(&|root| root.replace(";dir=", ";dir=16777220:"));
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert_eq!(installation(&restarted), id);
    assert!(restarted
        .authenticate(Some(&proof(&device, [1; 32])))
        .is_ok());
    rewrite(&|root| {
        let (volume, _) = root.split_once(";dir=").unwrap();
        format!("{volume};dir=16777220:1:2")
    });
    let moved = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    assert_eq!(moved.status(), InstallationStatus::SetupRequired);
}

#[test]
fn rotation_with_a_lost_reply_keeps_the_id_and_ends_the_old_generation() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let device = enroll(&identity, "enroll", [1; 32]);
    let old = proof(&device, [1; 32]);
    let (_, mut signal) = identity.watch(Some(&old)).unwrap();
    let rotated = identity.rotate(Some(&old), "rot-1", &[2; 32]).unwrap();
    assert_eq!(rotated.device_id, device.device_id);
    assert_eq!(rotated.generation, 2);
    assert_eq!(signal.borrow_and_update().generation, 2);
    // The reply was lost: the old proof no longer works, the new one
    // retrieves the same receipt.
    assert!(identity.rotate(Some(&old), "rot-1", &[2; 32]).is_err());
    let new = proof(&device, [2; 32]);
    assert_eq!(
        identity.rotate(Some(&new), "rot-1", &[2; 32]).unwrap(),
        rotated
    );
    assert!(identity.authenticate(Some(&old)).is_err());
    assert_eq!(identity.authenticate(Some(&new)).unwrap().generation, 2);
}

#[test]
fn owner_rebind_after_credential_loss_has_one_winner_and_survives_retries() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let device = enroll(&identity, "enroll", [1; 32]);
    // The credential is lost (Keychain reset, re-signed app).
    let listed = identity.list_recoverable(&owner()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, "active");
    let generation = listed[0].generation;
    let won = identity
        .rebind(
            &owner(),
            "rb-1",
            &device.device_id,
            generation,
            &[2; 32],
            "",
        )
        .unwrap();
    assert_eq!(won.device_id, device.device_id);
    // A concurrent attempt from the same listing loses.
    let lost = identity
        .rebind(
            &owner(),
            "rb-2",
            &device.device_id,
            generation,
            &[3; 32],
            "",
        )
        .unwrap_err();
    assert_eq!(lost.code(), tonic::Code::Aborted);
    // The winner's lost reply is retrieved with its own secret only.
    assert_eq!(
        identity
            .rebind(
                &owner(),
                "rb-1",
                &device.device_id,
                generation,
                &[2; 32],
                ""
            )
            .unwrap(),
        won
    );
    assert!(identity
        .rebind(
            &owner(),
            "rb-1",
            &device.device_id,
            generation,
            &[3; 32],
            ""
        )
        .is_err());
    assert!(identity
        .authenticate(Some(&proof(&device, [1; 32])))
        .is_err());
    assert!(identity
        .authenticate(Some(&proof(&device, [2; 32])))
        .is_ok());
    // A plain enrollment stays available and gets its own record.
    let fresh = enroll(&identity, "fresh", [4; 32]);
    assert_ne!(fresh.device_id, device.device_id);
}

#[test]
fn copied_root_loses_desktop_admission_until_fresh_setup() {
    let original = tempfile::tempdir().unwrap();
    let host = Arc::new(MemoryBinding::default());
    let identity = identity(original.path(), &host);
    let first_id = installation(&identity);
    let device = enroll(&identity, "enroll", [1; 32]);
    let device_proof = proof(&device, [1; 32]);
    // An already-paired phone, under the existing registry contract.
    let phones = crate::agentd::phones::PhoneRegistry::load(original.path()).unwrap();
    let code = phones
        .create_pairing("phone", crate::agentd::phones::PhoneScope::View)
        .unwrap();
    let paired = phones.redeem(&code.code).unwrap();

    let copy_root = |into: &Path| {
        for name in [INSTALLATION_FILE, DEVICES_FILE, "phones.json"] {
            std::fs::copy(original.path().join(name), into.join(name)).unwrap();
        }
    };
    // A second root on the same host, and the same root on another host.
    let same_host = tempfile::tempdir().unwrap();
    copy_root(same_host.path());
    let other_host = tempfile::tempdir().unwrap();
    copy_root(other_host.path());
    for (root, os) in [
        (same_host.path(), host.clone()),
        (other_host.path(), Arc::new(MemoryBinding::default())),
    ] {
        let copy = super::DesktopIdentity::new(root, os.clone() as Arc<dyn OsBinding>);
        assert_eq!(copy.status(), InstallationStatus::SetupRequired);
        assert_eq!(
            copy.authenticate(Some(&device_proof)).unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
        assert!(copy.enroll(&owner(), "x", &[5; 32], "").is_err());
        // The phone keeps its ID, token and scope on the copied registry.
        let copied_phones = crate::agentd::phones::PhoneRegistry::load(root).unwrap();
        let phone = copied_phones.authenticate(&paired.token).unwrap();
        assert_eq!(phone.id, paired.phone.id);
        assert_eq!(phone.scope, paired.phone.scope);

        // Explicit setup: a new ID, the old proof denied, the old device
        // recoverable only by owner-approved rebind to a fresh ID.
        let (new_id, quarantined) = copy.initialize(&owner()).unwrap();
        assert_ne!(new_id, first_id);
        assert_eq!(quarantined, 1);
        assert_eq!(copy.status(), InstallationStatus::Verified(new_id.clone()));
        assert!(copy.authenticate(Some(&device_proof)).is_err());
        let listed = copy.list_recoverable(&owner()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, "quarantined");
        let recovered = copy
            .rebind(&owner(), "rb", &device.device_id, 0, &[6; 32], "")
            .unwrap();
        assert_ne!(recovered.device_id, device.device_id);
        assert_eq!(recovered.installation_id, new_id);
        let second = copy
            .rebind(&owner(), "rb-again", &device.device_id, 0, &[7; 32], "")
            .unwrap_err();
        assert_eq!(second.code(), tonic::Code::Aborted);
        // Phone revocation still behaves as shipped.
        assert!(copied_phones.revoke(&paired.phone.id).unwrap());
        assert!(copied_phones.authenticate(&paired.token).is_none());
    }
    // The original, still holding its binding, keeps its identity.
    let restored = super::DesktopIdentity::new(original.path(), host.clone() as Arc<dyn OsBinding>);
    assert_eq!(installation(&restored), first_id);
    assert!(restored.authenticate(Some(&device_proof)).is_ok());
    assert_eq!(
        restored.initialize(&owner()).unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
}

#[test]
fn transient_credential_store_error_leaves_admission_unavailable_then_retries() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let first = installation(&identity(root.path(), &os));
    os.fail_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let identity = identity_with(root.path(), &os, NO_BACKGROUND_RETRY);
    assert_eq!(identity.status(), InstallationStatus::Unavailable);
    assert_eq!(
        identity
            .enroll(&owner(), "r", &[1; 32], "")
            .unwrap_err()
            .code(),
        tonic::Code::Unavailable
    );
    os.fail_reads
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(identity.status(), InstallationStatus::Verified(first));
}

#[test]
fn unavailable_store_is_rechecked_at_most_once_per_interval() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    installation(&identity(root.path(), &os));
    os.fail_reads
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // The production interval.
    let identity = identity(root.path(), &os);
    let before = reads(&os);
    assert_eq!(identity.status(), InstallationStatus::Unavailable);
    assert_eq!(reads(&os), before + 1);
    os.fail_reads
        .store(false, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..5 {
        assert_eq!(identity.status(), InstallationStatus::Unavailable);
        assert_eq!(
            identity
                .enroll(&owner(), "r", &[1; 32], "")
                .unwrap_err()
                .code(),
            tonic::Code::Unavailable
        );
    }
    assert_eq!(reads(&os), before + 1, "re-checked inside the interval");
}

#[test]
fn unknown_store_fields_round_trip_and_verifiers_stay_private() {
    let root = tempfile::tempdir().unwrap();
    let os = Arc::new(MemoryBinding::default());
    let identity = identity(root.path(), &os);
    let device = enroll(&identity, "r", [1; 32]);
    let path = root.path().join(DEVICES_FILE);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["future_root"] = serde_json::json!(1);
    value["devices"][0]["future_device"] = serde_json::json!("kept");
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let restarted = super::DesktopIdentity::new(root.path(), os.clone() as Arc<dyn OsBinding>);
    restarted
        .rotate(Some(&proof(&device, [1; 32])), "rot", &[2; 32])
        .unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["future_root"], 1);
    assert_eq!(saved["devices"][0]["future_device"], "kept");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }
    // No response carries a verifier or secret.
    let listed = format!("{:?}", restarted.list_recoverable(&owner()).unwrap());
    assert!(!listed.contains(saved["devices"][0]["verifier"].as_str().unwrap()));
}

// --- End to end over the real listeners ---

struct Agent {
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    local_owner: SocketAddr,
    legacy: SocketAddr,
    service: GitTermAgentService,
}

impl Agent {
    fn records(&self) -> &Path {
        self._dirs.0.path()
    }
}

async fn agent(os: &Arc<MemoryBinding>) -> Agent {
    agent_fixture(os, false).await
}

async fn agent_fixture(os: &Arc<MemoryBinding>, health: bool) -> Agent {
    agent_fixture_with_dictation(os, health, false).await
}

async fn agent_fixture_with_dictation(
    os: &Arc<MemoryBinding>,
    health: bool,
    dictation: bool,
) -> Agent {
    agent_fixture_with_services(os, health, dictation, false).await
}

async fn agent_fixture_with_services(
    os: &Arc<MemoryBinding>,
    health: bool,
    #[cfg_attr(
        not(all(target_os = "macos", feature = "stt")),
        allow(unused_variables)
    )]
    dictation: bool,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] stage9: bool,
) -> Agent {
    let records = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    std::fs::write(
        config.path().join("workspaces.json"),
        r#"{"active_workspace":0,"workspaces":[]}"#,
    )
    .unwrap();
    let identity = super::DesktopIdentity::new(records.path(), os.clone() as Arc<dyn OsBinding>);
    let service = GitTermAgentService::new("fixture".into())
        .with_workspace_config_root(config.path().to_path_buf());
    let service = if health {
        let service = service.with_health(records.path());
        #[cfg(target_os = "macos")]
        let service = {
            let floor = crate::agentd::stage4::floor::Stage4Floor::load(records.path());
            service.with_stage4_floor(if stage9 { floor.with_stage9() } else { floor })
        };
        service
    } else {
        service
    };
    let service = service
        .with_local_host(records.path(), TOKEN.into())
        .unwrap()
        .with_desktop_identity(identity.clone());
    #[cfg(target_os = "macos")]
    let service = if stage9 {
        service.with_catalog_fixture(
            crate::agentd::workspace_catalog::rpc::CatalogService::for_agent(
                records.path(),
                config.path(),
                Arc::new("shared-bearer".into()),
                None,
                None,
            )
            .await
            .unwrap(),
        )
    } else {
        service
    };
    #[cfg(all(target_os = "macos", feature = "stt"))]
    let service = if dictation {
        let mut service = service;
        service.dictation = Some(crate::agentd::dictation::Service::new(
            records.path().into(),
            service.health_activity().clone(),
            tokio_util::sync::CancellationToken::new(),
        ));
        service
    } else {
        service
    };
    let listener = crate::agentd::local_owner_server::bind(records.path())
        .await
        .unwrap();
    let local_owner: SocketAddr =
        std::fs::read_to_string(records.path().join(local_owner::ADDRESS_FILE))
            .unwrap()
            .parse()
            .unwrap();
    service
        .desktop_listener()
        .store(true, std::sync::atomic::Ordering::SeqCst);
    tokio::spawn(crate::agentd::local_owner_server::serve(
        service.clone(),
        identity,
        Arc::new(TOKEN.into()),
        listener,
    ));
    // The legacy listener exactly as `serve` runs it.
    let fixture_service = service.clone();
    let legacy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let legacy = legacy_listener.local_addr().unwrap();
    tokio::spawn(crate::agentd::server::serve_bound(
        service,
        Arc::new("shared-bearer".into()),
        Arc::new(TOKEN.into()),
        legacy_listener,
    ));
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(legacy).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Agent {
        _dirs: (records, config),
        local_owner,
        legacy,
        service: fixture_service,
    }
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn observed_health_connection_names_the_stores_before_and_after_the_floor_rises() {
    use crate::agentd::protocol::v6::{lifecycle_client::LifecycleClient, WatchHealthRequest};
    use gitterm_core::{
        remote::{client::local_desktop_headers, stage4_client::LocalAgent},
        stage4,
    };

    let agent = agent_fixture(&Arc::new(MemoryBinding::default()), true).await;
    let local = LocalAgent::new(agent.local_owner, TOKEN.into());
    let (channel, _connection) = local_owner::channel_with_connection(&local, None)
        .await
        .unwrap();
    let mut handshake = GitTermAgentClient::new(channel.clone());
    let request = || {
        let mut request = Request::new(handshake_request());
        local_desktop_headers(&mut request, std::process::id());
        request
    };
    handshake.handshake(request()).await.unwrap();
    let mut request = Request::new(WatchHealthRequest {});
    gitterm_core::remote::client::local_owner_headers(&mut request);
    let mut watch = LifecycleClient::new(channel)
        .watch(request)
        .await
        .unwrap()
        .into_inner();
    assert!(watch.message().await.unwrap().unwrap().root.is_some());

    let floor = agent.service.stage4_floor().unwrap();
    let drain = floor.drain_connections();
    assert!(!drain.has_old_sessions());
    let lock = gitterm_core::state_lock::StateLock::acquire_named(
        agent.records(),
        ".health-floor-fixture.lock",
    )
    .unwrap();
    floor.raise(&lock, stage4::HANDOFF_CONNECTIONS).unwrap();
    drop(drain);
    let mut request = Request::new(handshake_request());
    local_desktop_headers(&mut request, std::process::id());
    handshake.handshake(request).await.unwrap();
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn stage9_floor_refuses_older_clients() {
    use crate::agentd::protocol::v6::{
        lifecycle_client::LifecycleClient, workspace_catalog_client::WorkspaceCatalogClient,
        CatalogMutationRequest, HostActionRequest, WatchHealthRequest,
    };
    use gitterm_core::{
        remote::{client::local_owner_headers, stage4_client::LocalAgent},
        stage4,
    };

    let agent =
        agent_fixture_with_services(&Arc::new(MemoryBinding::default()), true, false, true).await;
    let local = LocalAgent::new(agent.local_owner, TOKEN.into());
    let (owner, _) = local_owner::channel_with_connection(&local, None)
        .await
        .unwrap();
    fn old<T>(input: T) -> Request<T> {
        let mut request = Request::new(input);
        request.metadata_mut().insert(
            stage4::STORES_HEADER,
            "d,p,n,k,v,r,f,l,b,q".parse().unwrap(),
        );
        request
    }
    let mut owner_agent = GitTermAgentClient::new(owner.clone());
    let legacy_channel =
        tonic::transport::Endpoint::from_shared(format!("http://{}", agent.legacy))
            .unwrap()
            .connect()
            .await
            .unwrap();
    let mut bearer = GitTermAgentClient::new(legacy_channel.clone());
    let mut catalog = WorkspaceCatalogClient::new(legacy_channel);
    let token = std::fs::read_to_string(
        agent
            .records()
            .join(gitterm_core::remote::catalog::OWNER_TOKEN_FILE),
    )
    .unwrap();
    let mut legacy = old(HostActionRequest::default());
    legacy
        .metadata_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    for refused in [
        owner_agent
            .handshake(old(handshake_request()))
            .await
            .unwrap_err(),
        owner_agent
            .host_action(old(HostActionRequest::default()))
            .await
            .unwrap_err(),
        LifecycleClient::new(owner)
            .watch(old(WatchHealthRequest {}))
            .await
            .err()
            .unwrap(),
        bearer.host_action(legacy).await.unwrap_err(),
        catalog
            .mutate(with_bearer(CatalogMutationRequest::default(), token.trim()))
            .await
            .unwrap_err(),
    ] {
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert!(
            refused.message().starts_with(stage4::UPDATE_APP),
            "{refused}"
        );
    }
    let mut current = Request::new(handshake_request());
    local_owner_headers(&mut current);
    owner_agent.handshake(current).await.unwrap();
    bearer
        .handshake(with_bearer(handshake_request(), "shared-bearer"))
        .await
        .unwrap();
    assert_eq!(
        catalog
            .mutate(with_bearer(
                CatalogMutationRequest::default(),
                "shared-bearer"
            ))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument,
    );

    assert!(!agent.records().join(stage4::FLOOR_FILE).exists());
    assert_eq!(
        stage4::launcher_check(
            agent.records(),
            &["d", "p", "n", "k", "v", "r", "f", "l", "b", "q"]
        ),
        stage4::LauncherFloor::Mount,
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn second_gpui_instance_refused_by_agent() {
    use crate::agentd::protocol::v6::{lifecycle_client::LifecycleClient, WatchHealthRequest};
    use gitterm_core::remote::{
        client::local_desktop_headers,
        lifecycle::other_gpui_pid,
        metadata::{GPUI_INSTANCE, GPUI_ROOT},
        stage4_client::LocalAgent,
    };

    fn instance<T>(input: T, id: uuid::Uuid, pid: u32, root: &'static str) -> Request<T> {
        let mut request = Request::new(input);
        local_desktop_headers(&mut request, pid);
        request
            .metadata_mut()
            .insert(GPUI_INSTANCE, id.to_string().parse().unwrap());
        request
            .metadata_mut()
            .insert(GPUI_ROOT, root.parse().unwrap());
        request
    }

    let agent =
        agent_fixture_with_services(&Arc::new(MemoryBinding::default()), true, false, true).await;
    let local = LocalAgent::new(agent.local_owner, TOKEN.into());
    let channel = || local_owner::channel_with_connection(&local, None);
    let (first, _) = channel().await.unwrap();
    let (next, _) = channel().await.unwrap();
    let mut first_health = LifecycleClient::new(first);
    let mut next_health = LifecycleClient::new(next.clone());
    let mut next_rpc = GitTermAgentClient::new(next);
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    let pid = std::process::id();
    let mut first_stream = first_health
        .watch(instance(WatchHealthRequest {}, a, pid, "live"))
        .await
        .unwrap()
        .into_inner();
    first_stream.message().await.unwrap().unwrap();

    // This contender's first call is Handshake. Its other owner methods
    // are also fenced even though it never opens Watch.
    let refusal = next_rpc
        .handshake(instance(handshake_request(), b, pid, "live"))
        .await
        .unwrap_err();
    assert_eq!(other_gpui_pid(&refusal), Some(pid as i32));
    let refusal = next_rpc
        .host_action(instance(
            crate::agentd::protocol::v6::HostActionRequest::default(),
            b,
            pid,
            "live",
        ))
        .await
        .unwrap_err();
    assert_eq!(other_gpui_pid(&refusal), Some(pid as i32));

    let preview = next_health
        .watch(instance(
            WatchHealthRequest {},
            b,
            pid,
            "preview:%2Ffixture",
        ))
        .await
        .unwrap()
        .into_inner();
    let replacement = next_health
        .watch(instance(WatchHealthRequest {}, a, pid, "live"))
        .await
        .unwrap()
        .into_inner();
    drop(first_stream);
    let refusal = next_rpc
        .handshake(instance(handshake_request(), b, pid, "live"))
        .await
        .unwrap_err();
    assert_eq!(other_gpui_pid(&refusal), Some(pid as i32));

    drop(replacement);
    // Dropping the stream must release the claim even without another health event.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            match next_rpc
                .handshake(instance(handshake_request(), b, pid, "live"))
                .await
            {
                Ok(_) => break,
                Err(refusal) => assert_eq!(other_gpui_pid(&refusal), Some(pid as i32)),
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(preview);

    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let child_pid = child.id();
    child.wait().unwrap();
    // A terminated holder may still have an open HTTP/2 stream during relaunch.
    let dead = first_health
        .watch(instance(WatchHealthRequest {}, a, child_pid, "live"))
        .await
        .unwrap()
        .into_inner();
    let mut new = next_health
        .watch(instance(WatchHealthRequest {}, b, pid, "live"))
        .await
        .unwrap()
        .into_inner();
    drop(dead);
    new.message().await.unwrap().unwrap();
    let no_event = tokio::time::timeout(std::time::Duration::from_millis(50), new.message()).await;
    assert!(no_event.is_err());
}

fn with_device<T>(message: T, proof: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert(DEVICE_METADATA, proof.parse().unwrap());
    request
}

fn with_bearer<T>(message: T, token: &str) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

fn handshake_request() -> HandshakeRequest {
    HandshakeRequest {
        client_name: "test".into(),
        client_version: "0".into(),
        protocol_version: PROTOCOL_VERSION,
    }
}

async fn owner_channel(agent: &Agent) -> Channel {
    local_owner::channel(agent.local_owner, TOKEN.into(), None)
        .await
        .unwrap()
}

#[tokio::test]
async fn watch_projection_per_principal() {
    use crate::agentd::{
        lifecycle::CAPABILITY,
        mcp_credentials::Tokens,
        phones::{PhoneRegistry, PhoneScope},
        protocol::v6::{
            lifecycle_client::LifecycleClient, lifecycle_server::Lifecycle, AgentActivity,
            LifecycleState, WatchHealthRequest,
        },
    };
    let os = Arc::new(MemoryBinding::default());
    let agent = agent_fixture(&os, true).await;
    let owner = owner_channel(&agent).await;
    let shared = tonic::transport::Endpoint::from_shared(format!("http://{}", agent.legacy))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut handshake = GitTermAgentClient::new(owner.clone());
    assert!(handshake
        .handshake(handshake_request())
        .await
        .unwrap()
        .into_inner()
        .capabilities
        .iter()
        .any(|name| name == CAPABILITY));
    let mut handshake = GitTermAgentClient::new(shared.clone());
    assert!(handshake
        .handshake(with_bearer(handshake_request(), "shared-bearer"))
        .await
        .unwrap()
        .into_inner()
        .capabilities
        .iter()
        .any(|name| name == CAPABILITY));

    agent.service.health_activity().runs_changed(1);
    let mut owner_client = LifecycleClient::new(owner);
    let mut relayed = Request::new(WatchHealthRequest {});
    relayed.metadata_mut().insert(
        gitterm_core::remote::metadata::CONNECTION,
        "fixture-remote".parse().unwrap(),
    );
    assert_eq!(
        owner_client.watch(relayed).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    let mut owner_watch = owner_client
        .watch(WatchHealthRequest {})
        .await
        .unwrap()
        .into_inner();
    let full = owner_watch.message().await.unwrap().unwrap();
    assert_eq!(full.root.as_deref(), agent.records().to_str());
    assert_eq!(
        full.endpoint.as_deref(),
        Some(agent.local_owner.to_string().as_str())
    );
    assert_eq!(
        full.activity,
        Some(AgentActivity {
            runs: 1,
            ..Default::default()
        })
    );
    assert_eq!(full.state, LifecycleState::Ready as i32);

    let mut shared_client = LifecycleClient::new(shared);
    let mut relayed = with_bearer(WatchHealthRequest {}, "shared-bearer");
    relayed.metadata_mut().insert(
        gitterm_core::remote::metadata::CONNECTION,
        "fixture-remote".parse().unwrap(),
    );
    assert_eq!(
        shared_client.watch(relayed).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    let mut shared_watch = shared_client
        .watch(with_bearer(WatchHealthRequest {}, "shared-bearer"))
        .await
        .unwrap()
        .into_inner();
    let public = shared_watch.message().await.unwrap().unwrap();
    assert_eq!(public.agent_version, full.agent_version);
    assert_eq!(public.protocol, full.protocol);
    assert_eq!(public.capabilities, full.capabilities);
    assert_eq!(public.state, full.state);
    assert!(public.root.is_none() && public.endpoint.is_none() && public.activity.is_none());
    let mut remote = with_bearer(WatchHealthRequest {}, "shared-bearer");
    remote
        .extensions_mut()
        .insert(tonic::transport::server::TcpConnectInfo {
            local_addr: Some(agent.legacy),
            remote_addr: Some("192.0.2.1:1234".parse().unwrap()),
        });
    let lifecycle = agent.service.health_service(None, true).unwrap();
    let mut remote_watch = lifecycle.watch(remote).await.unwrap().into_inner();
    use futures_util::StreamExt as _;
    assert_eq!(remote_watch.next().await.unwrap().unwrap(), public);
    let legacy_owner = shared_client
        .watch(with_bearer(WatchHealthRequest {}, TOKEN))
        .await
        .unwrap()
        .into_inner()
        .message()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy_owner.root, full.root);
    assert_eq!(legacy_owner.activity, full.activity);
    assert_eq!(
        legacy_owner.endpoint.as_deref(),
        Some(agent.legacy.to_string().as_str())
    );
    // When the bearer credentials are identical, knowing that value on
    // loopback cannot replace the local-owner proof.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let same_token = Arc::new(TOKEN.to_owned());
    let server = tokio::spawn(crate::agentd::server::serve_bound(
        agent.service.clone(),
        same_token.clone(),
        same_token,
        listener,
    ));
    let ambiguous = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    assert_eq!(
        LifecycleClient::new(ambiguous)
            .watch(with_bearer(WatchHealthRequest {}, TOKEN))
            .await
            .unwrap()
            .into_inner()
            .message()
            .await
            .unwrap()
            .unwrap(),
        public
    );
    server.abort();

    agent.service.health_activity().runs_changed(2);
    assert_eq!(
        owner_watch
            .message()
            .await
            .unwrap()
            .unwrap()
            .activity
            .unwrap()
            .runs,
        2
    );
    let status = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        shared_watch.message(),
    )
    .await;
    assert!(
        status.is_err(),
        "shared watcher woke on a private activity transition"
    );

    let phones = PhoneRegistry::load(agent.records()).unwrap();
    let phone = phones
        .redeem(
            &phones
                .create_pairing("Fixture phone", PhoneScope::View)
                .unwrap()
                .code,
        )
        .unwrap();
    let mcp = Tokens::load_or_create(agent.records()).unwrap();
    for token in [&phone.token, &mcp.task, &mcp.browser] {
        assert_eq!(
            shared_client
                .watch(with_bearer(WatchHealthRequest {}, token))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
    }
}

#[tokio::test]
async fn old_client_without_enrollment_keeps_v6_behaviour() {
    let os = Arc::new(MemoryBinding::default());
    let agent = agent(&os).await;
    let legacy = tonic::transport::Endpoint::from_shared(format!("http://{}", agent.legacy))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut old = GitTermAgentClient::new(legacy.clone());
    let handshake = old
        .handshake(with_bearer(handshake_request(), TOKEN))
        .await
        .unwrap()
        .into_inner();
    assert!(handshake.installation_id.is_empty());
    assert!(!handshake
        .capabilities
        .iter()
        .any(|c| c.starts_with("desktop_identity")));
    // It does say the local-owner listener is up.
    assert!(handshake
        .capabilities
        .iter()
        .any(|c| c == local_owner::LOCAL_OWNER_LISTENER_CAPABILITY));
    // Owner operations still pass the legacy owner check: the browser host
    // is simply not installed (PermissionDenied would mean refused).
    let owner_op = old
        .browser_ui(with_bearer(BrowserUiRequest::default(), TOKEN))
        .await
        .unwrap_err();
    assert_eq!(owner_op.code(), tonic::Code::Unimplemented);
    // The shared bearer is admitted but is not the local owner.
    let shared = old
        .browser_ui(with_bearer(BrowserUiRequest::default(), "shared-bearer"))
        .await
        .unwrap_err();
    assert_eq!(shared.code(), tonic::Code::PermissionDenied);
    // Desktop identity is not served on the legacy listener at all, and no
    // Keychain binding was made for an old client.
    let enrolled = DesktopIdentityClient::new(legacy)
        .enroll_device(with_bearer(
            EnrollDeviceRequest {
                request_id: "r".into(),
                secret: vec![1; 32],
                label: String::new(),
            },
            TOKEN,
        ))
        .await
        .unwrap_err();
    assert_eq!(enrolled.code(), tonic::Code::Unimplemented);
    assert!(os.items.lock().unwrap().is_empty());

    // Positive control: the new client on the local-owner listener sees the
    // installation and the capability, and the same owner operation.
    let mut new = GitTermAgentClient::new(owner_channel(&agent).await);
    let handshake = new
        .handshake(handshake_request())
        .await
        .unwrap()
        .into_inner();
    assert!(!handshake.installation_id.is_empty());
    assert!(handshake
        .capabilities
        .iter()
        .any(|c| c == DESKTOP_IDENTITY_CAPABILITY));
    assert_eq!(
        new.browser_ui(BrowserUiRequest::default())
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unimplemented
    );
}

/// The legacy Handshake tells "desktop identity unavailable" apart from an
/// older agent, which sends neither capability.
#[tokio::test]
async fn legacy_handshake_reports_desktop_identity_unavailable_without_a_listener() {
    use crate::agentd::protocol::v6::git_term_agent_server::GitTermAgent;
    let service = GitTermAgentService::new("fixture".into());
    let handshake = service
        .handshake(Request::new(handshake_request()))
        .await
        .unwrap()
        .into_inner();
    assert!(handshake
        .capabilities
        .iter()
        .any(|c| c == local_owner::DESKTOP_IDENTITY_UNAVAILABLE_CAPABILITY));
    assert!(!handshake
        .capabilities
        .iter()
        .any(|c| c == local_owner::LOCAL_OWNER_LISTENER_CAPABILITY));
    service
        .desktop_listener()
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let handshake = service
        .handshake(Request::new(handshake_request()))
        .await
        .unwrap()
        .into_inner();
    assert!(handshake
        .capabilities
        .iter()
        .any(|c| c == local_owner::LOCAL_OWNER_LISTENER_CAPABILITY));
    assert!(!handshake
        .capabilities
        .iter()
        .any(|c| c == local_owner::DESKTOP_IDENTITY_UNAVAILABLE_CAPABILITY));
}

#[tokio::test]
async fn unauthenticated_connect_touches_no_keychain_and_creates_no_files() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let os = Arc::new(MemoryBinding::default());
    let agent = agent(&os).await;
    // A caller without the token, a plain gRPC client and raw bytes.
    assert!(
        local_owner::channel(agent.local_owner, "guessed".into(), None)
            .await
            .is_err()
    );
    if let Ok(plain) =
        tonic::transport::Endpoint::from_shared(format!("http://{}", agent.local_owner))
            .unwrap()
            .connect()
            .await
    {
        assert!(GitTermAgentClient::new(plain)
            .handshake(with_bearer(handshake_request(), TOKEN))
            .await
            .is_err());
    }
    let mut raw = tokio::net::TcpStream::connect(agent.local_owner)
        .await
        .unwrap();
    raw.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let mut sink = Vec::new();
    let _ = tokio::time::timeout(local_owner::PROOF_TIMEOUT * 2, raw.read_to_end(&mut sink)).await;
    assert_eq!(reads(&os), 0);
    assert!(os.items.lock().unwrap().is_empty());
    assert!(!agent.records().join(INSTALLATION_FILE).exists());
    assert!(!agent.records().join(DEVICES_FILE).exists());
    // Positive control: a proven connection makes the binding, and gets the
    // installation ID inside TLS on its very first connection.
    let (_, installation_id) = local_owner::connect(agent.local_owner, TOKEN, None)
        .await
        .unwrap();
    assert!(!installation_id.is_empty());
    assert!(!os.items.lock().unwrap().is_empty());
    assert!(agent.records().join(INSTALLATION_FILE).exists());
}

#[tokio::test]
async fn local_owner_listener_refuses_a_wrong_token_and_plain_grpc() {
    let os = Arc::new(MemoryBinding::default());
    let agent = agent(&os).await;
    assert!(
        local_owner::channel(agent.local_owner, "guessed".into(), None)
            .await
            .is_err()
    );
    let plain = tonic::transport::Endpoint::from_shared(format!("http://{}", agent.local_owner))
        .unwrap()
        .connect()
        .await;
    if let Ok(plain) = plain {
        assert!(GitTermAgentClient::new(plain)
            .handshake(with_bearer(handshake_request(), TOKEN))
            .await
            .is_err());
    }
    // Positive control.
    assert!(GitTermAgentClient::new(owner_channel(&agent).await)
        .handshake(handshake_request())
        .await
        .is_ok());
}

#[cfg(all(target_os = "macos", feature = "stt"))]
#[tokio::test]
async fn dictation_admits_only_local_owner_and_install_requires_local_owner() {
    use crate::agentd::protocol::v6::{
        dictation_client::DictationClient, CancelInstallRequest, DictationState,
        DictationStatusRequest, InstallModelRequest,
    };
    use gitterm_core::remote::phone::phones::{PhoneRegistry, PhoneScope};

    let os = Arc::new(MemoryBinding::default());
    let agent = agent_fixture_with_dictation(&os, true, true).await;
    let owner = owner_channel(&agent).await;
    let shared = tonic::transport::Endpoint::from_shared(format!("http://{}", agent.legacy))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let phones = PhoneRegistry::load(agent.records()).unwrap();
    let pairing = phones
        .create_pairing("synthetic phone", PhoneScope::Act)
        .unwrap();
    let paired = phones.redeem(&pairing.code).unwrap();
    assert!(phones.authenticate(&paired.token).is_some());

    let mut client = DictationClient::new(owner.clone());
    let request = || {
        let mut request = Request::new(DictationStatusRequest {});
        request
            .metadata_mut()
            .insert("gitterm-dictation", "v1".parse().unwrap());
        request
    };
    let status = client.status(request()).await.unwrap().into_inner();
    assert_eq!(status.state(), DictationState::Preparing);
    let mut watch = client.watch_status(request()).await.unwrap().into_inner();
    assert_eq!(watch.message().await.unwrap(), Some(status));
    assert_eq!(
        client
            .status(DictationStatusRequest {})
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition,
    );

    // The owner reaches validation before any fetch. The negative cases
    // below are denied before validation and never reach the download code.
    let mut install = Request::new(InstallModelRequest {
        request_id: "invalid".into(),
    });
    install
        .metadata_mut()
        .insert("gitterm-dictation", "v1".parse().unwrap());
    assert_eq!(
        client.install_model(install).await.unwrap_err().code(),
        tonic::Code::InvalidArgument
    );

    let handshake = GitTermAgentClient::new(owner.clone())
        .handshake(handshake_request())
        .await
        .unwrap()
        .into_inner();
    assert!(handshake
        .capabilities
        .iter()
        .any(|cap| cap == "dictation_v1"));
    let handshake = GitTermAgentClient::new(shared.clone())
        .handshake(with_bearer(handshake_request(), "shared-bearer"))
        .await
        .unwrap()
        .into_inner();
    assert!(!handshake
        .capabilities
        .iter()
        .any(|cap| cap == "dictation_v1"));

    for (channel, token, relay) in [
        (shared.clone(), "shared-bearer", false),
        (shared.clone(), "shared-bearer", true),
        (shared.clone(), paired.token.as_str(), false),
        (shared, "wrong-token", false),
        (owner, "shared-bearer", true),
    ] {
        let mut request = with_bearer(DictationStatusRequest {}, token);
        request
            .metadata_mut()
            .insert("gitterm-dictation", "v1".parse().unwrap());
        if relay {
            request.metadata_mut().insert(
                gitterm_core::remote::metadata::CONNECTION,
                "remote-fixture".parse().unwrap(),
            );
        }
        assert_eq!(
            DictationClient::new(channel.clone())
                .status(request)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::PermissionDenied
        );
        let mut install = with_bearer(
            InstallModelRequest {
                request_id: "invalid".into(),
            },
            token,
        );
        let mut cancel = with_bearer(
            CancelInstallRequest {
                request_id: "invalid".into(),
            },
            token,
        );
        install
            .metadata_mut()
            .insert("gitterm-dictation", "v1".parse().unwrap());
        cancel
            .metadata_mut()
            .insert("gitterm-dictation", "v1".parse().unwrap());
        if relay {
            let relay = gitterm_core::remote::metadata::CONNECTION;
            install
                .metadata_mut()
                .insert(relay, "remote-fixture".parse().unwrap());
            cancel
                .metadata_mut()
                .insert(relay, "remote-fixture".parse().unwrap());
        }
        let mut client = DictationClient::new(channel);
        assert_eq!(
            client.install_model(install).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(
            client.cancel_install(cancel).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
    }

    assert!(
        local_owner::channel(agent.local_owner, "wrong-owner-token".into(), None)
            .await
            .is_err()
    );
}

/// The desktop holds no bearer for this Mac's agent, so a call that dials the
/// configured endpoint itself is refused there ("missing or invalid bearer").
#[tokio::test]
async fn desktop_reads_reach_the_agent_over_the_local_owner_channel() {
    use gitterm_core::remote::client::{RemoteAgentBackend, RemoteAgentClientConfig};
    let os = Arc::new(MemoryBinding::default());
    let agent = agent(&os).await;
    std::fs::write(agent.records().join("token"), TOKEN).unwrap();
    let desktop = RemoteAgentBackend::local_owner(
        RemoteAgentClientConfig {
            remote_id: "local".into(),
            name: "This Mac's agent".into(),
            endpoint: format!("http://{}", agent.legacy),
            token_ref: String::new(),
        },
        agent.records().to_path_buf(),
        "0",
    );
    desktop.handshake().await.unwrap();
    // Past the owner check: this fixture has no task host behind the calls.
    let error = desktop.watch_prs(None).await.unwrap_err().to_string();
    assert!(error.contains("PR owner is unavailable"), "{error}");
    let error = desktop.get_plan_limits().await.unwrap_err().to_string();
    assert!(
        error.contains("plan limits owner is unavailable"),
        "{error}"
    );
    for error in [
        desktop.list_chat_facts(Vec::new()).await.err(),
        desktop.snapshot_checkouts().await.err(),
    ]
    .into_iter()
    .flatten()
    {
        assert!(!error.to_string().contains("bearer"), "{error}");
    }
    // Only `channel()` may dial the endpoint; every call goes through it.
    let source = include_str!("../../crates/gitterm-core/src/remote/client.rs");
    assert_eq!(
        source
            .matches("connect_channel(&self.config.endpoint)")
            .count(),
        1
    );
}

#[tokio::test]
async fn revoked_device_stream_ends_and_next_request_is_refused_end_to_end() {
    let os = Arc::new(MemoryBinding::default());
    let agent = agent(&os).await;
    let channel = owner_channel(&agent).await;
    let mut client = DesktopIdentityClient::new(channel);
    let enroll = |request_id: &str, secret: u8| EnrollDeviceRequest {
        request_id: request_id.into(),
        secret: vec![secret; 32],
        label: "laptop".into(),
    };
    let admin = client
        .enroll_device(enroll("admin", 9))
        .await
        .unwrap()
        .into_inner();
    let target = client
        .enroll_device(enroll("target", 1))
        .await
        .unwrap()
        .into_inner();
    // A lost reply retried end to end returns the same receipt.
    assert_eq!(
        client
            .enroll_device(enroll("target", 1))
            .await
            .unwrap()
            .into_inner(),
        target
    );
    let target_proof = device_proof(&target.device_id, &[1; 32]);
    // An owner-token-only caller has no device stream.
    assert_eq!(
        client
            .watch_device(WatchDeviceRequest {})
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    let mut stream = client
        .watch_device(with_device(WatchDeviceRequest {}, &target_proof))
        .await
        .unwrap()
        .into_inner();
    let first = stream.message().await.unwrap().unwrap();
    assert_eq!(first.device_id, target.device_id);
    let revoked = client
        .revoke_device(with_device(
            RevokeDeviceRequest {
                device_id: target.device_id.clone(),
            },
            &device_proof(&admin.device_id, &[9; 32]),
        ))
        .await
        .unwrap()
        .into_inner();
    assert!(revoked.revoked);
    let ended = tokio::time::timeout(std::time::Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(ended.code(), tonic::Code::Unauthenticated);
    for status in [
        client
            .watch_device(with_device(WatchDeviceRequest {}, &target_proof))
            .await
            .unwrap_err(),
        client
            .rotate_device(with_device(
                RotateDeviceRequest {
                    request_id: "rot".into(),
                    new_secret: vec![3; 32],
                },
                &target_proof,
            ))
            .await
            .unwrap_err(),
    ] {
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }
    // Positive control: the admin device's stream still opens.
    assert!(client
        .watch_device(with_device(
            WatchDeviceRequest {},
            &device_proof(&admin.device_id, &[9; 32])
        ))
        .await
        .is_ok());
}

#[tokio::test]
async fn copied_root_handshake_requires_setup_then_advertises_a_new_installation() {
    // An agent on a root whose installation file is bound nowhere: copied
    // from another host, or restored without its OS binding.
    let copy = tempfile::tempdir().unwrap();
    let other_host = Arc::new(MemoryBinding::default());
    let identity =
        super::DesktopIdentity::new(copy.path(), other_host.clone() as Arc<dyn OsBinding>);
    // Seed the copy with an installation file bound nowhere.
    std::fs::write(
        copy.path().join(INSTALLATION_FILE),
        r#"{"version":1,"installation_id":"copied","created_unix_secs":1}"#,
    )
    .unwrap();
    let config = tempfile::tempdir().unwrap();
    let service = GitTermAgentService::new("copy".into())
        .with_workspace_config_root(config.path().to_path_buf())
        .with_local_host(copy.path(), TOKEN.into())
        .unwrap()
        .with_desktop_identity(identity.clone());
    let listener = crate::agentd::local_owner_server::bind(copy.path())
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(crate::agentd::local_owner_server::serve(
        service,
        identity,
        Arc::new(TOKEN.into()),
        listener,
    ));
    let channel = local_owner::channel(address, TOKEN.into(), None)
        .await
        .unwrap();
    let handshake = GitTermAgentClient::new(channel.clone())
        .handshake(handshake_request())
        .await
        .unwrap()
        .into_inner();
    assert!(handshake.installation_id.is_empty());
    assert!(handshake
        .capabilities
        .iter()
        .any(|c| c == DESKTOP_IDENTITY_SETUP_CAPABILITY));
    let mut client = DesktopIdentityClient::new(channel);
    assert_eq!(
        client
            .enroll_device(EnrollDeviceRequest {
                request_id: "r".into(),
                secret: vec![1; 32],
                label: String::new(),
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    let initialized = client
        .initialize_installation(InitializeInstallationRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_ne!(initialized.installation_id, "copied");
    // A client that saved the old installation refuses the new one before
    // presenting any device credential; a fresh trust setup accepts it.
    assert!(
        local_owner::channel(address, TOKEN.into(), Some("copied".into()))
            .await
            .is_err()
    );
    let trusted = local_owner::channel(
        address,
        TOKEN.into(),
        Some(initialized.installation_id.clone()),
    )
    .await
    .unwrap();
    let handshake = GitTermAgentClient::new(trusted.clone())
        .handshake(handshake_request())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(handshake.installation_id, initialized.installation_id);
    let mut client = DesktopIdentityClient::new(trusted);
    assert!(client
        .list_recoverable_devices(ListRecoverableDevicesRequest {})
        .await
        .unwrap()
        .into_inner()
        .devices
        .is_empty());
    let receipt = client
        .enroll_device(EnrollDeviceRequest {
            request_id: "r".into(),
            secret: vec![1; 32],
            label: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(receipt.installation_id, initialized.installation_id);
    let rebound = client
        .rebind_device(RebindDeviceRequest {
            request_id: "rb".into(),
            device_id: receipt.device_id.clone(),
            generation: receipt.generation,
            new_secret: vec![2; 32],
            label: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(rebound.device_id, receipt.device_id);
}

/// Slice 2 part C, item 1: the desktop half of enrollment, as the app runs
/// it (core `stage4_client`) against a real local-owner listener.
#[tokio::test]
async fn desktop_enrollment_client() {
    use gitterm_core::remote::stage4_client::{
        self, DeviceVault, LocalAgent, MemoryVault, Stage4Error, TRUSTED_ACCOUNT,
    };
    let os = Arc::new(MemoryBinding::default());
    let agent = agent(&os).await;
    // The agent down: no address file.
    let empty = tempfile::tempdir().unwrap();
    assert!(matches!(
        LocalAgent::read(empty.path()),
        Err(Stage4Error::AgentUnavailable(_))
    ));
    std::fs::write(agent.records().join(stage4_client::TOKEN_FILE), TOKEN).unwrap();
    let local = LocalAgent::read(agent.records()).unwrap();
    let vault = MemoryVault::default();
    let first = stage4_client::open(&local, &vault, &[], false, "desk")
        .await
        .unwrap();
    assert!(!first.device_id.is_empty());
    assert_eq!(
        vault.read(TRUSTED_ACCOUNT).unwrap().unwrap(),
        first.installation_id.as_bytes()
    );
    // The device proof is accepted on a device-proof RPC.
    let mut status = first.watch_device().await.unwrap();
    assert!(status.message().await.unwrap().is_some());

    // A second launch reuses the saved device.
    let again = stage4_client::open(&local, &vault, &[], false, "desk")
        .await
        .unwrap();
    assert_eq!(again.device_id, first.device_id);

    // A lost enrollment reply: the saved request and secret are retried and
    // the agent returns the original receipt, not a second device.
    let saved = vault.read(&first.installation_id).unwrap().unwrap();
    let mut pending: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    pending["device_id"] = "".into();
    vault
        .write(
            &first.installation_id,
            &serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();
    let retried = stage4_client::open(&local, &vault, &[], false, "desk")
        .await
        .unwrap();
    assert_eq!(retried.device_id, first.device_id);

    // Another installation is refused before any device credential is sent,
    // until the owner trusts it.
    vault
        .write(TRUSTED_ACCOUNT, b"another-installation")
        .unwrap();
    assert!(matches!(
        stage4_client::open(&local, &vault, &[], false, "desk").await,
        Err(Stage4Error::NewInstallation { .. })
    ));
    let trusted = stage4_client::open(&local, &vault, &[], true, "desk")
        .await
        .unwrap();
    assert_eq!(trusted.installation_id, first.installation_id);
    // A wrong owner token never connects.
    let wrong = LocalAgent::new(local.address, "guessed".into());
    assert!(matches!(
        stage4_client::open(&wrong, &vault, &[], false, "desk").await,
        Err(Stage4Error::AgentDown(_))
    ));
}
