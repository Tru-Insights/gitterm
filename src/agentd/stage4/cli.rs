//! `gitterm-v6-agent state-activate [--gpui-root PATH [--yes]]` (plan
//! §2.4): activate the Stage 4 stores on a host without a GPUI, over the
//! local-owner listener like a desktop would.
//!
//! `state-activate --repair [--desktop-root PATH]` runs with the agent
//! stopped and makes handoff D usable again when the agent refuses to start
//! (`Stage4Host::repair`).

use std::path::{Path, PathBuf};

use crate::agentd::protocol::v6 as pb;

pub struct Options {
    pub gpui_root: Option<PathBuf>,
    pub confirmed: bool,
    pub repair: bool,
    pub desktop_root: Option<PathBuf>,
}

pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        gpui_root: None,
        confirmed: false,
        repair: false,
        desktop_root: None,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--gpui-root" => {
                let path = PathBuf::from(args.next().ok_or("--gpui-root requires a path")?);
                if !path.is_absolute() {
                    return Err("--gpui-root must be an absolute path".into());
                }
                options.gpui_root = Some(path);
            }
            "--yes" => options.confirmed = true,
            "--repair" => options.repair = true,
            "--desktop-root" => {
                let path = PathBuf::from(args.next().ok_or("--desktop-root requires a path")?);
                if !path.is_absolute() {
                    return Err("--desktop-root must be an absolute path".into());
                }
                options.desktop_root = Some(path);
            }
            _ => return Err(format!("unknown state-activate option: {arg}")),
        }
    }
    if options.confirmed && options.gpui_root.is_none() {
        return Err("--yes confirms a --gpui-root".into());
    }
    if options.repair && options.gpui_root.is_some() {
        return Err("--repair does not take --gpui-root".into());
    }
    if options.desktop_root.is_some() && !options.repair {
        return Err("--desktop-root is a --repair option".into());
    }
    Ok(options)
}

/// `--repair`, in this process: the agent must be stopped, since it holds
/// the Stage 4 writer lock while it runs.
pub fn repair(agent_root: &Path, desktop_root: Option<&Path>) -> Result<String, String> {
    use std::sync::Arc;
    let floor = Arc::new(super::floor::Stage4Floor::load(agent_root));
    let host = super::host::Stage4Host::open(agent_root, floor)
        .map_err(|error| format!("stop the agent first ({error})"))?;
    host.repair(desktop_root).map_err(|error| error.to_string())
}

/// What an unconfirmed `--gpui-root` prints; nothing is sent.
pub fn confirmation_needed(root: &Path) -> String {
    format!(
        "This imports the layouts in {} as this host's presentation seed. \
         Nothing was changed. Run again with --yes to confirm.",
        root.display()
    )
}

/// Run the activation through the agent at `agent_root`.
pub async fn run(
    agent_root: &Path,
    options: Options,
) -> Result<Vec<pb::Stage4HandoffReceipt>, String> {
    if let (Some(root), false) = (&options.gpui_root, options.confirmed) {
        return Err(confirmation_needed(root));
    }
    let read = |name: &str| {
        std::fs::read_to_string(agent_root.join(name))
            .map(|text| text.trim().to_owned())
            .map_err(|error| format!("read {}: {error}", agent_root.join(name).display()))
    };
    let address = read(gitterm_core::remote::local_owner::ADDRESS_FILE)
        .map_err(|error| format!("the agent's local-owner listener is not running ({error})"))?
        .parse()
        .map_err(|error| format!("local-owner address: {error}"))?;
    let token = read("token")?;
    let channel = gitterm_core::remote::local_owner::channel(address, token, None)
        .await
        .map_err(|error| format!("connect to the agent: {error}"))?;
    let mut client = pb::stage4_activation_client::Stage4ActivationClient::new(channel);
    let mut request = tonic::Request::new(pb::ActivateDesktopStateRequest {
        gpui_root: options
            .gpui_root
            .map(|root| root.to_string_lossy().into_owned())
            .unwrap_or_default(),
        files: vec![],
        confirmed: options.confirmed,
    });
    request.metadata_mut().insert(
        gitterm_core::stage4::STORES_HEADER,
        gitterm_core::stage4::stores_header_value(gitterm_core::stage4::CLIENT_STORES)
            .parse()
            .expect("handoff names are valid ASCII metadata"),
    );
    let response = client
        .activate_desktop_state(request)
        .await
        .map_err(|status| status.message().to_owned())?;
    let mut receipts = response.into_inner().receipts;
    for handoff in [
        gitterm_core::stage4::HANDOFF_WORK,
        gitterm_core::stage4::HANDOFF_REVIEW_MARKS,
    ] {
        if !receipts.iter().any(|receipt| receipt.handoff == handoff) {
            let receipt = client
                .activate_store(pb::ActivateStoreRequest {
                    handoff: handoff.into(),
                })
                .await
                .map_err(|status| status.message().to_owned())?;
            receipts.push(receipt.into_inner());
        }
    }
    Ok(receipts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_options() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(parse(args(&[]).into_iter()).unwrap().gpui_root.is_none());
        let options = parse(args(&["--gpui-root", "/x", "--yes"]).into_iter()).unwrap();
        assert_eq!(options.gpui_root.as_deref(), Some(Path::new("/x")));
        assert!(options.confirmed);
        assert!(parse(args(&["--gpui-root", "rel"]).into_iter()).is_err());
        assert!(parse(args(&["--yes"]).into_iter()).is_err());
        assert!(parse(args(&["--other"]).into_iter()).is_err());
        let repair = parse(args(&["--repair", "--desktop-root", "/d"]).into_iter()).unwrap();
        assert!(repair.repair);
        assert!(parse(args(&["--desktop-root", "/d"]).into_iter()).is_err());
        assert!(parse(args(&["--repair", "--gpui-root", "/x"]).into_iter()).is_err());
    }

    #[tokio::test]
    async fn an_unconfirmed_gpui_root_changes_nothing() {
        let agent = tempfile::tempdir().unwrap();
        let error = run(
            agent.path(),
            Options {
                gpui_root: Some("/somewhere".into()),
                confirmed: false,
                repair: false,
                desktop_root: None,
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("Nothing was changed"), "{error}");
        // No connection was attempted: no address file was even read.
        assert_eq!(std::fs::read_dir(agent.path()).unwrap().count(), 0);
    }
}
