use super::*;
use gitterm_core::{
    chat::context::ProbeStatus,
    chat::types::{HarnessCommand, RuntimeRequestKind},
    preview::{Preview, ProtectedRoots},
};
use gitterm_gpui_chat::{PermissionDecision, QuestionAnswer, adapter::ReceiptState};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

fn bound(controller: &Controller, intent: ChatIntent) -> ChatIntent {
    let id = match &intent {
        ChatIntent::Permission { request_id, .. }
        | ChatIntent::AnswerQuestion { request_id, .. }
        | ChatIntent::DismissQuestion { request_id } => request_id,
        _ => return intent,
    };
    let identity = controller
        .adapter
        .state()
        .request_identity(&controller.source, &[], id)
        .expect("synthetic pending request");
    ChatIntent::Answer {
        identity,
        answer: Box::new(intent),
    }
}
pub(super) fn fixture() -> (tempfile::TempDir, Arc<Preview>) {
    let dir = tempfile::tempdir_in("/private/tmp").unwrap();
    let root = dir.path().join("preview");
    let preview = Arc::new(
        Preview::validate(
            &root,
            ProtectedRoots::new(&dir.path().join("host"), [dir.path().join("production")]).unwrap(),
        )
        .unwrap(),
    );
    (dir, preview)
}
pub(super) fn script(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}
pub(super) fn independent_clone(cwd: &Path) {
    std::fs::create_dir_all(cwd.join(".git/objects/info")).unwrap();
    std::fs::create_dir_all(cwd.join(".git/refs/heads")).unwrap();
    std::fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        cwd.join(".git/config"),
        "[core]\nrepositoryformatversion = 0\n",
    )
    .unwrap();
}

#[test]
fn restored_launch_settings_update_chips_without_notes_but_user_changes_are_recorded() {
    use gitterm_core::chat::types::{AgentBackend, SettingChange};
    use gitterm_gpui_chat::{
        composer::{ComposerState, LaunchSettings},
        model::ChatModel,
    };

    let mut controller = Controller::new();
    // resume_configured replaces the preview adapter before loading saved history.
    controller.adapter = ChatAdapter::default();
    controller.source = controller.adapter.begin_runtime(controller.target.clone());
    controller
        .adapter
        .bind_session(Some("synthetic-session".into()));
    let (ticket, _) = controller
        .adapter
        .begin_history(controller.target.clone(), controller.config.clone())
        .unwrap();
    let settings = LaunchSettings {
        model: "opus".into(),
        permission_mode: "auto".into(),
        effort: None,
    };
    controller.seed_launch(&settings);
    controller
        .adapter
        .complete_history(
            &ticket,
            &controller.target,
            AgentBackend::Claude,
            Ok(vec![AgentEvent::user_prompt("synthetic saved prompt")]),
        )
        .unwrap();
    let mut composer = ComposerState::default();
    composer.project(controller.adapter.state(), None);
    assert_eq!(composer.model, "opus");
    assert_eq!(composer.mode, "Auto mode");
    let confirmed = &controller.adapter.state().acknowledged;
    assert_eq!(confirmed.effort.as_ref().unwrap().effort, None);
    assert_eq!(
        ChatModel::from_conversation(&controller.adapter.state().conversation)
            .rows
            .len(),
        1,
        "Restoring launch settings must not add transcript notes"
    );

    controller
        .adapter
        .receive(
            &controller.source,
            &controller.target,
            AgentEvent::Harness(HarnessEvent::Ready {
                session_id: Some("synthetic-session".into()),
                permission_mode: Some("auto".into()),
                models: vec![
                    serde_json::json!({"value": "opus", "displayName": "Opus", "supportsEffort": true}),
                    serde_json::json!({"value": "sonnet", "displayName": "Sonnet", "supportsEffort": true}),
                ],
                modes: vec![],
                commands: vec![],
            }),
            None,
            |_, _| {},
        )
        .unwrap();
    composer.project(controller.adapter.state(), None);
    assert_eq!(composer.model, "Opus");
    assert_eq!(composer.mode, "Auto mode");
    assert_eq!(composer.effort, "Auto · 200k");
    for (change, ack, note) in [
        (
            SettingChange::Model("sonnet".into()),
            HarnessEvent::ModelChanged("sonnet".into()),
            "Model · Sonnet",
        ),
        (
            SettingChange::Mode("plan".into()),
            HarnessEvent::PermissionModeChanged("plan".into()),
            "Permission mode · Plan mode",
        ),
        (
            SettingChange::Effort(Some("high".into())),
            HarnessEvent::EffortChanged {
                effort: Some("high".into()),
                applied: None,
            },
            "Effort · high",
        ),
    ] {
        let prepared = controller
            .adapter
            .admit(
                ChatIntent::ChangeSetting { change },
                Admission {
                    authority: session::State {
                        target: controller.target.clone(),
                        control: session::TurnControl::Harness,
                        task_live: false,
                        last_tab: false,
                    },
                    config: controller.config.clone(),
                    process_running: true,
                    just_spawned: false,
                    message_id: "synthetic-message".into(),
                },
            )
            .unwrap();
        let (receipt, _) = controller
            .adapter
            .execute(prepared, &controller.target, 1, |_| Ok(()));
        assert_eq!(receipt.state, ReceiptState::ChannelAccepted);
        let update = controller
            .adapter
            .receive(
                &controller.source,
                &controller.target,
                AgentEvent::Harness(ack.clone()),
                None,
                |_, _| {},
            )
            .unwrap();
        composer.project(controller.adapter.state(), update.event.as_ref());
        let model = ChatModel::from_conversation(&controller.adapter.state().conversation);
        assert_eq!(model.rows.last().unwrap().body, note);
        let count = model.rows.len();
        controller
            .adapter
            .receive(
                &controller.source,
                &controller.target,
                AgentEvent::Harness(ack),
                None,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(
            ChatModel::from_conversation(&controller.adapter.state().conversation)
                .rows
                .len(),
            count,
            "Repeated acknowledgements must not duplicate notes, as in Iced"
        );
    }
    assert_eq!(composer.model, "Sonnet");
    assert_eq!(composer.mode, "Plan mode");
    assert!(composer.effort.starts_with("High"));
}

#[test]
fn fake_help_missing_restricted_refuses_and_success_does_not_grant_authority() {
    let (dir, preview) = fixture();
    let help = "  --restricted  restricted\n  --strict-mcp-config  strict\n  --safe-mode  safe\n  --permission-mode <mode> (choices: \"default\", \"acceptEdits\")\n";
    for (help, supported) in [
        (help.to_owned(), true),
        (help.replace("--restricted", "--unknown"), false),
    ] {
        let path = script(
            dir.path(),
            "fake-help",
            &format!(
                "#!/bin/sh\n[ \"$1\" = --help ] || exit 9\nprintf '%s' {}\n",
                super::provider::quote(&help)
            ),
        );
        let provider = Provider::fixture(preview.clone(), &path).unwrap();
        let output = std::process::Command::new(path)
            .arg("--help")
            .env_clear()
            .envs(provider.spec.environment())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            super::fence::check_help(std::str::from_utf8(&output.stdout).unwrap()).is_ok(),
            supported
        );
        // Help alone cannot supply account evidence to the launch gate.
        assert!(
            super::auth::personal_auth(
                Some(0),
                &output.stdout,
                &preview.provider(),
                super::auth::AUTH_STATUS_SCHEMA
            )
            .is_err()
        );
    }
}

#[test]
fn workspace_requires_independent_clone_without_shared_metadata_or_preview_overlap() {
    let (dir, preview) = fixture();
    let provider = Provider::fixture(preview.clone(), Path::new("/fake/claude")).unwrap();
    let cwd = dir.path().join("clone");
    std::fs::create_dir(&cwd).unwrap();
    assert!(provider.validate_workspace(&cwd).is_err());
    independent_clone(&cwd);
    provider.validate_workspace(&cwd).unwrap();
    std::fs::create_dir(cwd.join("src")).unwrap();
    assert!(provider.validate_workspace(&cwd.join("src")).is_err());
    for redirect in [
        "commondir",
        "worktrees",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        let path = cwd.join(".git").join(redirect);
        std::fs::write(&path, ".\n").unwrap();
        assert!(provider.validate_workspace(&cwd).is_err(), "{redirect}");
        std::fs::remove_file(path).unwrap();
    }
    let linked = dir.path().join("linked");
    std::fs::create_dir(&linked).unwrap();
    std::fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", cwd.join(".git").display()),
    )
    .unwrap();
    assert!(provider.validate_workspace(&linked).is_err());
    std::fs::remove_file(linked.join(".git")).unwrap();
    symlink(cwd.join(".git"), linked.join(".git")).unwrap();
    assert!(provider.validate_workspace(&linked).is_err());
    std::fs::rename(cwd.join(".git/config"), cwd.join("config-backup")).unwrap();
    symlink(cwd.join("config-backup"), cwd.join(".git/config")).unwrap();
    assert!(provider.validate_workspace(&cwd).is_err());
    independent_clone(&preview.root().join("clone"));
    assert!(
        provider
            .validate_workspace(&preview.root().join("clone"))
            .is_err()
    );
}
#[test]
fn provider_roots_refuse_protected_overlap_relative_alias_and_replacement() {
    let (dir, preview) = fixture();
    let home = dir.path().join("host");
    for root in [
        PathBuf::from("relative"),
        home.clone(),
        home.join(".claude"),
        home.join(".config/gitterm-v6/nested"),
    ] {
        assert!(crate::preview::config_dir(Some(root.into_os_string()), &home).is_err());
    }
    let alias = dir.path().join("alias");
    std::fs::create_dir(preview.root()).unwrap();
    symlink(preview.root(), &alias).unwrap();
    assert!(crate::preview::config_dir(Some(alias.into_os_string()), &home).is_err());
    let provider = Provider::fixture(preview.clone(), Path::new("/fake/claude")).unwrap();
    provider.prepare().unwrap();
    assert_eq!(
        provider.spec.environment()[std::ffi::OsStr::new("CLAUDE_CONFIG_DIR")],
        preview.provider()
    );
    std::fs::rename(preview.provider(), preview.root().join("old-provider")).unwrap();
    symlink(dir.path().join("production"), preview.provider()).unwrap();
    assert!(provider.prepare().is_err());
    assert!(Provider::fixture(preview, Path::new("/fake/claude")).is_err());
}
#[tokio::test]
async fn probe_both_states_and_environment_are_rooted_and_success_does_not_open_c2() {
    let (dir, preview) = fixture();
    for (method, code, expected) in [
        ("claude.ai", 0, ProbeStatus::ReportedLogin),
        ("none", 1, ProbeStatus::NotLoggedIn),
        ("api_key", 0, ProbeStatus::Unavailable),
    ] {
        let fake = script(
            dir.path(),
            "fake-claude",
            &format!(
                "#!/bin/sh\n/usr/bin/env > '{}'\nprintf '{{\"authMethod\":\"{method}\",\"configDirectory\":\"%s\"}}' \"$CLAUDE_CONFIG_DIR\"\nexit {code}\n",
                dir.path().join("environment").display()
            ),
        );
        let provider = Provider::fixture(preview.clone(), &fake).unwrap();
        assert_eq!(provider.fake_probe().await.unwrap(), expected);
        // The display probe's partial schema cannot authorize a launch.
        let partial = serde_json::json!({"authMethod":method,"configDirectory":preview.provider()});
        assert!(
            super::auth::personal_auth(
                Some(code),
                &serde_json::to_vec(&partial).unwrap(),
                &preview.provider(),
                super::auth::AUTH_STATUS_SCHEMA
            )
            .is_err()
        );
        let env = std::fs::read_to_string(dir.path().join("environment")).unwrap();
        for forbidden in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_API_KEY_HELPER",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_API_KEY_HELPER",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "GITTERM_TASK_MCP_URL",
            "HTTP_PROXY",
            "DYLD_INSERT_LIBRARIES",
        ] {
            assert!(
                !provider
                    .spec
                    .environment()
                    .contains_key(std::ffi::OsStr::new(forbidden))
            );
            assert!(
                !env.lines()
                    .any(|line| line.starts_with(&format!("{forbidden}=")))
            );
        }
        assert!(provider.sign_in_command().contains("env -i"));
        assert!(provider.sign_in_command().contains(&format!(
            "CLAUDE_CONFIG_DIR={}",
            preview.provider().display()
        )));
        assert!(provider.sign_in_command().ends_with("Then /login"));
        for effect in [
            gitterm_core::preview::Effect::Worker,
            gitterm_core::preview::Effect::Resume,
            gitterm_core::preview::Effect::Helper,
            gitterm_core::preview::Effect::Agent,
        ] {
            assert!(
                crate::preview::executable(
                    Some(&preview),
                    effect,
                    Path::new("/phone/remote/imported-id")
                )
                .is_err()
            );
        }
    }
}
#[tokio::test]
async fn malformed_mismatched_oversized_and_hung_probe_fail_closed() {
    let (dir, preview) = fixture();
    for body in [
        "printf garbage",
        "printf '{\"authMethod\":\"claude.ai\",\"configDirectory\":\"/wrong\"}'",
        "/usr/bin/head -c 17000 /dev/zero",
        "exec /bin/sleep 5",
    ] {
        let fake = script(dir.path(), "fake-status", &format!("#!/bin/sh\n{body}\n"));
        let provider = Provider::fixture(preview.clone(), &fake).unwrap();
        assert_eq!(
            provider.fake_probe().await.unwrap(),
            ProbeStatus::Unavailable
        );
    }
}
fn event(controller: &mut Controller, event: HarnessEvent) {
    let source = controller.source.clone();
    assert!(
        controller
            .apply_runtime_outcome(&source, RuntimeEvent::Harness(event))
            .is_some()
    );
}
fn request(id: &str, kind: RuntimeRequestKind) -> HarnessEvent {
    HarnessEvent::RuntimeRequest {
        request_id: id.into(),
        tool_use_id: "tool".into(),
        kind,
    }
}
#[test]
fn uncorrelated_ports_refuse_send_stop_permission_question_and_stale_stamps() {
    let mut controller = Controller::new();
    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    controller.runtime = Some(Session::from_port(sender, true).into());
    controller.ready = true;
    let (receipt, _) = controller.dispatch(bound(
        &controller,
        ChatIntent::Send {
            text: "Hello preview".into(),
            images: vec![],
        },
    ));
    assert_eq!(
        receipt.state,
        ReceiptState::Rejected("correlated writes require a native Claude host".into())
    );
    assert!(receipt.state.label().contains("Rejected"));
    assert!(commands.try_recv().is_err());
    event(
        &mut controller,
        HarnessEvent::TurnStarted {
            session_id: Some("preview-only".into()),
            model: None,
        },
    );
    let (receipt, _) = controller.dispatch(bound(&controller, ChatIntent::Stop));
    assert_eq!(
        receipt.state,
        ReceiptState::Rejected("correlated writes require a native Claude host".into())
    );
    assert!(commands.try_recv().is_err());
    event(
        &mut controller,
        request(
            "permission",
            RuntimeRequestKind::Permission {
                tool_name: "Write".into(),
                input: serde_json::json!({}),
                suggestions: vec![],
                decision_reason: None,
            },
        ),
    );
    let (receipt, _) = controller.dispatch(bound(
        &controller,
        ChatIntent::Permission {
            request_id: "permission".into(),
            decision: PermissionDecision::Deny {
                reason: String::new(),
            },
        },
    ));
    assert_eq!(
        receipt.state,
        ReceiptState::Rejected("correlated writes require a native Claude host".into())
    );
    assert!(commands.try_recv().is_err());
    event(
        &mut controller,
        request(
            "question",
            RuntimeRequestKind::Question {
                questions: serde_json::json!([{"question":"Shape?","options":[{"label":"Square"}]}]),
            },
        ),
    );
    let (receipt, _) = controller.dispatch(bound(
        &controller,
        ChatIntent::AnswerQuestion {
            request_id: "question".into(),
            answers: vec![QuestionAnswer {
                question: "Shape?".into(),
                selected: vec!["Square".into()],
                free_text: None,
            }],
        },
    ));
    assert_eq!(
        receipt.state,
        ReceiptState::Rejected("correlated writes require a native Claude host".into())
    );
    assert!(commands.try_recv().is_err());
    let stale = controller.source.clone();
    controller.source = controller.adapter.begin_runtime(controller.target.clone());
    assert!(
        controller
            .apply_runtime_outcome(
                &stale,
                RuntimeEvent::Harness(HarnessEvent::TextDelta("stale".into()))
            )
            .is_none()
    );
}

#[gpui::test]
fn pane_owns_one_receiver_projects_adapter_and_saves_only_accepted_events(
    cx: &mut gpui::TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (dir, preview) = fixture();
    let saved = SavedChat {
        uid: "synthetic-pane".into(),
        cwd: dir.path().to_owned(),
        provider: preview.provider(),
        session_id: None,
        records: vec![],
    };
    let (pane, cx) = cx
        .add_window_view(|window, cx| ChatPane::history(RuntimeShutdown::new(), saved, window, cx));
    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
    pane.update_in(cx, |pane, window, cx| {
        pane.install_runtime(
            Session::from_port(sender, true).into(),
            receiver,
            window,
            cx,
        );
    });
    events
        .send(RuntimeEvent::Harness(HarnessEvent::Ready {
            session_id: None,
            permission_mode: None,
            models: vec![],
            modes: vec![],
            commands: vec![],
        }))
        .unwrap();
    cx.run_until_parked();
    let callback = ChatPane::intent_callback(pane.downgrade());
    cx.update(|_, cx| {
        let receipt = callback(
            ChatIntent::Send {
                text: "Pane prompt".into(),
                images: vec![],
            },
            cx,
        );
        assert_eq!(
            receipt.state,
            ReceiptState::Rejected("correlated writes require a native Claude host".into())
        );
    });
    pane.update(cx, |pane, _| {
        assert!(pane.controller.ready);
        assert!(
            !pane
                .saved
                .records
                .iter()
                .any(|r| matches!(&r.entry, Entry::UserPrompt(text) if text == "Pane prompt"))
        );
        let stale = pane.controller.source.clone();
        pane.controller.source = pane
            .controller
            .adapter
            .begin_runtime(pane.controller.target.clone());
        assert!(
            pane.controller
                .apply_runtime_outcome(
                    &stale,
                    RuntimeEvent::Harness(HarnessEvent::TextDelta("stale".into()))
                )
                .is_none()
        );
        assert!(pane.saved.session_id.is_none());
    });
    assert!(commands.try_recv().is_err());
    pane.update(cx, |pane, cx| pane.close(cx));
    assert!(matches!(
        commands.try_recv().unwrap(),
        HarnessCommand::Shutdown
    ));
}

#[gpui::test]
fn resume_failure_keeps_one_read_only_message_and_fresh_chat_action(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (dir, preview) = fixture();
    let saved = SavedChat {
        uid: "missing-session-pane".into(),
        cwd: dir.path().to_owned(),
        provider: preview.provider(),
        session_id: Some("missing-session".into()),
        records: vec![],
    };
    let (pane, cx) = cx
        .add_window_view(|window, cx| ChatPane::history(RuntimeShutdown::new(), saved, window, cx));
    let error = "Saved Claude session not found: missing-session";
    pane.update_in(cx, |pane, _, cx| pane.resume_failed(error.into(), cx));
    crate::workspace_bar::tests::draw(cx);

    assert!(cx.debug_bounds("chat-read-only-note").is_some());
    assert!(cx.debug_bounds("resume-failure-recovery").is_some());
    assert!(cx.debug_bounds("start-fresh-chat").is_some());
    pane.read_with(cx, |pane, _| {
        assert_eq!(pane.resume_error.as_deref(), Some(error))
    });
}

#[tokio::test]
async fn fake_runtime_probe_fresh_launch_send_answers_stop_and_shutdown() {
    let (dir, preview) = fixture();
    let python = std::process::Command::new("python3")
        .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(python.status.success());
    let program = format!(
        r##"#!{}
import json, sys, os
from pathlib import Path
if sys.argv[1:] == ['--help']:
    print('  --restricted\n  --strict-mcp-config\n  --safe-mode\n  --permission-mode <mode> (choices: "manual")')
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status', '--json']:
    print(json.dumps({{'fixture_signed_in':True,'fixture_method':'fixture_personal','fixture_plan':'fixture_pro','fixture_root':os.environ['CLAUDE_CONFIG_DIR'],'fixture_provider':'fixture_first_party'}}))
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status']:
    print(json.dumps({{'authMethod':'claude.ai', 'configDirectory':os.environ['CLAUDE_CONFIG_DIR']}}))
    sys.exit(0)
assert not any(a.startswith('--resume') for a in sys.argv)
assert '--no-chrome' in sys.argv
assert os.environ['CLAUDE_CONFIG_DIR'].endswith('/providers/claude')
assert not any(k.startswith('ANTHROPIC_') for k in os.environ)
Path('launch.json').write_text(json.dumps({{'cwd':os.getcwd(), 'env':dict(os.environ), 'args':sys.argv}}))
def read(): return json.loads(sys.stdin.readline())
def emit(x): print(json.dumps(x), flush=True)
init = read()
emit({{'type':'control_response','response':{{'subtype':'success','request_id':init['request_id'],'response':{{'models':[]}}}}}})
prompt = read()
assert prompt['type'] == 'user'
emit({{'type':'system','subtype':'init','session_id':'preview-created-id','model':'synthetic'}})
emit({{'type':'control_request','request_id':'permission','request':{{'subtype':'can_use_tool','tool_name':'Write','tool_use_id':'write','input':{{'file_path':'sample'}}}}}})
assert read()['response']['response']['behavior'] == 'deny'
emit({{'type':'control_request','request_id':'question','request':{{'subtype':'can_use_tool','tool_name':'AskUserQuestion','tool_use_id':'ask','input':{{'questions':[{{'question':'Shape?','options':[{{'label':'Square'}}]}}]}}}}}})
assert read()['response']['response']['updatedInput']['answers'] == {{'Shape?':'Square'}}
assert read()['request']['subtype'] == 'interrupt'
emit({{'type':'result','subtype':'error_during_execution','is_error':True,'errors':['Interrupted'],'usage':{{}}}})
assert not sys.stdin.read()
"##,
        String::from_utf8(python.stdout).unwrap().trim()
    );
    let fake = script(dir.path(), "fake-claude", &program);
    let provider = Arc::new(Provider::fixture(preview.clone(), &fake).unwrap());
    let cwd = dir.path().join("checkout");
    independent_clone(&cwd);
    let (runtime, mut events) = provider
        .clone()
        .fake_start(cwd.clone(), vec![])
        .await
        .unwrap()
        .unwrap();
    let mut controller = Controller::new();
    controller.runtime = Some(runtime);
    let mut written = 0;
    let mut raw_written = 0;
    loop {
        let next = tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
            .await
            .unwrap()
            .unwrap();
        let intent = match &next {
            RuntimeEvent::Harness(next) => match next {
                HarnessEvent::Ready { .. } => Some(ChatIntent::Send {
                    text: "Synthetic test".into(),
                    images: vec![],
                }),
                HarnessEvent::RuntimeRequest {
                    request_id,
                    kind: RuntimeRequestKind::Permission { .. },
                    ..
                } => Some(ChatIntent::Permission {
                    request_id: request_id.clone(),
                    decision: PermissionDecision::Deny {
                        reason: String::new(),
                    },
                }),
                HarnessEvent::RuntimeRequest {
                    request_id,
                    kind: RuntimeRequestKind::Question { .. },
                    ..
                } => Some(ChatIntent::AnswerQuestion {
                    request_id: request_id.clone(),
                    answers: vec![QuestionAnswer {
                        question: "Shape?".into(),
                        selected: vec!["Square".into()],
                        free_text: None,
                    }],
                }),
                HarnessEvent::RuntimeRequestResolved { request_id } if request_id == "question" => {
                    Some(ChatIntent::Stop)
                }
                HarnessEvent::TurnCompleted { .. } => {
                    controller
                        .runtime
                        .as_ref()
                        .unwrap()
                        .send(HarnessCommand::Shutdown)
                        .unwrap();
                    None
                }
                HarnessEvent::Error(error) => panic!("fake runtime: {error}"),
                _ => None,
            },
            RuntimeEvent::CommandOutcome { .. } => None,
        };
        let exited = matches!(
            next,
            RuntimeEvent::Harness(HarnessEvent::ProcessExited { .. })
        );
        let is_outcome = matches!(&next, RuntimeEvent::CommandOutcome { .. });
        if matches!(
            &next,
            RuntimeEvent::CommandOutcome {
                outcome: DeliveryOutcome::Written,
                ..
            }
        ) {
            raw_written += 1;
        }
        let source = controller.source.clone();
        if let Some(update) = controller.apply_runtime_outcome(&source, next) {
            for receipt in update.receipts {
                if receipt.state == ReceiptState::Written {
                    written += 1;
                }
                if is_outcome {
                    assert_eq!(receipt.state, ReceiptState::Written);
                } else {
                    assert!(matches!(
                        receipt.state,
                        ReceiptState::Resolved | ReceiptState::Uncertain(_)
                    ));
                }
            }
        }
        if let Some(intent) = intent {
            assert_eq!(
                controller.dispatch(bound(&controller, intent)).0.state,
                ReceiptState::ChannelAccepted
            );
        }
        if exited {
            break;
        }
    }
    controller
        .runtime
        .as_mut()
        .unwrap()
        .completed()
        .await
        .unwrap();
    assert_eq!(
        raw_written, 4,
        "send, deny, question and interrupt must all receive actual write outcomes"
    );
    assert_eq!(
        written, 2,
        "send and stop are Written; already resolved answers retain Resolved"
    );
    assert_eq!(controller.runtime.as_ref().unwrap().local_pid(), None);
    assert_eq!(
        controller.adapter.state().session_id.as_deref(),
        Some("preview-created-id")
    );
    let launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(cwd.join("launch.json")).unwrap()).unwrap();
    assert_eq!(launch["cwd"], cwd.to_str().unwrap());
    assert_eq!(
        launch["env"]["CLAUDE_CONFIG_DIR"],
        preview.provider().to_str().unwrap()
    );
    let fake = script(
        dir.path(),
        "fake-unsigned",
        "#!/bin/sh\nprintf '{\"authMethod\":\"none\",\"configDirectory\":\"%s\"}' \"$CLAUDE_CONFIG_DIR\"\nexit 1\n",
    );
    let unsigned = Arc::new(Provider::fixture(preview, &fake).unwrap());
    assert!(unsigned.fake_start(cwd, vec![]).await.unwrap().is_none());
}

#[test]
fn preview_history_roundtrips_in_guarded_catalog_and_invalid_metadata_preserves_file() {
    let (dir, preview) = fixture();
    let writer = Arc::new(crate::preview::Writer::new(preview.claim_writer().unwrap()));
    let mut store = crate::workspace_config::WorkspaceStore::guarded(writer.clone());
    let chat = SavedChat {
        uid: "synthetic-created".into(),
        cwd: dir.path().join("checkout"),
        provider: preview.provider(),
        session_id: Some("new-id-only".into()),
        records: vec![Record {
            at_ms: None,
            entry: Entry::Harness(HarnessEvent::TextDelta("Saved text".into())),
        }],
    };
    store.chats.push(chat);
    store.save(&[]).unwrap();
    let mut loaded = crate::workspace_config::WorkspaceStore::guarded(writer.clone());
    loaded.load().unwrap();
    assert_eq!(loaded.chats.len(), 1);
    assert_eq!(loaded.chats[0].session_id.as_deref(), Some("new-id-only"));
    assert_eq!(loaded.chats[0].records, store.chats[0].records);
    assert_eq!(loaded.chats[0].provider, preview.provider());
    let path = preview.root().join("local-workspaces.json");
    let mut invalid: serde_json::Value =
        serde_json::from_slice(&writer.read(&path).unwrap()).unwrap();
    invalid["preview_chats"][0]["cwd"] = serde_json::json!("relative");
    let bytes = serde_json::to_vec(&invalid).unwrap();
    writer.replace_layout(&path, &bytes).unwrap();
    assert!(loaded.load().is_err());
    assert!(loaded.save(&[]).is_err());
    assert_eq!(writer.read(&path).unwrap(), bytes);
    assert!(
        !path.exists(),
        "Stage 4: the Preview catalog stays in memory"
    );
}

#[test]
fn sign_in_command_quotes_provider_and_executable_paths_without_shell_expansion() {
    let (dir, _) = fixture();
    let root = dir.path().join("preview ' $(false)");
    let preview = Arc::new(
        Preview::validate(
            &root,
            ProtectedRoots::new(&dir.path().join("host"), []).unwrap(),
        )
        .unwrap(),
    );
    let marker = dir.path().join("environment");
    let fake = script(
        dir.path(),
        "fake claude ' $(false)",
        &format!("#!/bin/sh\n/usr/bin/env > '{}'\n", marker.display()),
    );
    let provider = Provider::fixture(preview.clone(), &fake).unwrap();
    provider.prepare().unwrap();
    let command = provider.sign_in_command();
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", command.lines().next().unwrap()])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let env = std::fs::read_to_string(marker).unwrap();
    assert!(
        env.lines()
            .any(|line| line == format!("CLAUDE_CONFIG_DIR={}", preview.provider().display()))
    );
}

#[gpui::test]
fn quit_route_drains_a_closed_slow_child_before_platform_termination(
    cx: &mut gpui::TestAppContext,
) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;

    cx.background_executor.allow_parking();
    let (dir, preview) = fixture();
    let exit_gate_path = dir.path().join("exit-gate");
    let exit_gate = UnixListener::bind(&exit_gate_path).unwrap();
    let python = std::process::Command::new("python3")
        .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(python.status.success());
    let fake = script(
        dir.path(),
        "fake-slow-claude",
        &format!(
            r##"#!{}
import json, sys, os, socket, time
from pathlib import Path
if sys.argv[1:] == ['--help']:
    print('  --restricted\n  --strict-mcp-config\n  --safe-mode\n  --permission-mode <mode> (choices: "manual")')
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status', '--json']:
    print(json.dumps({{'fixture_signed_in':True,'fixture_method':'fixture_personal','fixture_plan':'fixture_pro','fixture_root':os.environ['CLAUDE_CONFIG_DIR'],'fixture_provider':'fixture_first_party'}}))
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status']:
    print(json.dumps({{'authMethod':'claude.ai','configDirectory':os.environ['CLAUDE_CONFIG_DIR']}}))
    sys.exit(0)
init = json.loads(sys.stdin.readline())
print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':init['request_id'],'response':{{'models':[]}}}}}}), flush=True)
assert not sys.stdin.read()
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as gate:
    gate.connect({})
    gate.sendall(b'c')
    assert gate.recv(1) == b'x'
time.sleep(0.45)
Path('reaped-marker').write_text('finished')
"##,
            String::from_utf8(python.stdout).unwrap().trim(),
            serde_json::to_string(&exit_gate_path).unwrap()
        ),
    );
    let provider = Arc::new(Provider::fixture(preview.clone(), &fake).unwrap());
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let cwd = dir.path().join("checkout");
    independent_clone(&cwd);
    let (runtime, mut events) = executor
        .block_on(provider.clone().fake_start(cwd.clone(), vec![]))
        .unwrap()
        .unwrap();
    executor.block_on(async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                RuntimeEvent::Harness(HarnessEvent::Ready { .. })
            ) {
                break;
            }
        }
    });
    let pid = runtime.local_pid().unwrap();
    assert!(super::lease::ProviderLease::claim(&preview).is_err());
    // Explicit pane close gives up the view, but the application still owns the
    // completion via its queue. This is exactly the prior detached-close gap.
    let lifetime = crate::lifetime::Lifetime::acquire(&preview).unwrap();
    let mut app = cx.new_app();
    app.update(|app| {
        app.set_global(lifetime.barrier.clone());
        app.set_global(crate::lifetime::Shutdown::new(lifetime));
    });
    let gate = Rc::new(std::cell::RefCell::new(
        None::<std::os::unix::net::UnixStream>,
    ));
    let release = gate.clone();
    app.update(|app| {
        app.on_app_quit(move |_| {
            // GPUI's block_with_timeout uses wall time, not the test clock.
            // Start the child's existing slow exit only once quit begins, so
            // descheduling before quit cannot consume the delay being tested.
            release
                .borrow_mut()
                .take()
                .unwrap()
                .write_all(b"x")
                .unwrap();
            std::future::ready(())
        })
        .detach();
    });
    let owner = app.new(|cx| {
        crate::WorkspaceOwner::new(
            crate::workspace_status::WorkspaceStatus::default(),
            None,
            cx,
        )
    });
    let shutdown = owner.read_with(&app, |owner, _| owner.chat_shutdown.clone());
    assert!(shutdown.enqueue(runtime).is_ok());
    let (mut child, _) = exit_gate.accept().unwrap();
    let mut closed = [0];
    child.read_exact(&mut closed).unwrap();
    assert_eq!(&closed, b"c");
    *gate.borrow_mut() = Some(child);
    assert!(
        super::lease::ProviderLease::claim(&preview).is_err(),
        "lease must survive pane close"
    );
    let marker = cwd.join("reaped-marker");
    let root = preview.root().to_path_buf();
    app.update(|app| {
        app.on_app_quit(move |app| {
            let marker = marker.clone();
            let root = root.clone();
            app.global::<crate::lifetime::Barrier>().register(
                "verify-chat-completion",
                move || {
                    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "finished");
                    let output = std::process::Command::new("/bin/ps")
                        .args(["-p", &pid.to_string(), "-o", "stat="])
                        .output()
                        .unwrap();
                    assert!(
                        output.stdout.is_empty(),
                        "fake child still exists after quit drain"
                    );
                    assert!(
                        gitterm_core::state_lock::StateLock::acquire(&root).is_err(),
                        "lock released before completion"
                    );
                    Ok(())
                },
            );
            std::future::ready(())
        })
        .detach();
    });
    let start = std::time::Instant::now();
    app.update(crate::lifetime::quit);
    let lease =
        super::lease::ProviderLease::claim(&preview).expect("lease released after quit drain");
    drop(lease);
    assert!(start.elapsed() > gpui::SHUTDOWN_TIMEOUT);
    assert!(
        !preview.root().join(".gpui-shutdown-pending").exists(),
        "quit completion failed"
    );
    gitterm_core::state_lock::StateLock::acquire(preview.root()).unwrap();
}

#[gpui::test]
fn preview_pane_focus_forwards_to_the_native_chat(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use gpui::Focusable as _;
    cx.update(gpui_component::init);
    let (dir, preview) = fixture();
    let saved = SavedChat {
        uid: "synthetic-focus".into(),
        cwd: dir.path().to_owned(),
        provider: preview.provider(),
        session_id: None,
        records: vec![],
    };
    let (pane, cx) = cx.add_window_view(|window, cx| {
        let chat = cx.new(|cx| ChatPane::history(RuntimeShutdown::new(), saved, window, cx));
        crate::pane::Pane::new(
            "preview-focus".into(),
            "Claude preview".into(),
            crate::pane::PaneKind::PreviewChat(chat),
            crate::data::WorkspaceId::fixture(1),
            Rc::new(crate::data::SampleData),
            window,
            cx,
        )
    });
    pane.update_in(cx, |pane, window, cx| {
        let crate::pane::PaneContent::PreviewChat(chat) = &pane.content else {
            unreachable!()
        };
        let expected = chat.read(cx).view.focus_handle(cx);
        assert_eq!(pane.focus_handle(cx), expected);
        pane.focus_handle(cx).focus(window, cx);
        assert!(expected.is_focused(window));
    });
}

#[test]
fn correlated_receipts_are_stamped_and_preserve_all_delivery_states() {
    use gitterm_gpui_chat::adapter::DeliveryOutcome as AdapterOutcome;
    for (outcome, expected) in [
        (DeliveryOutcome::Written, ReceiptState::Written),
        (
            DeliveryOutcome::Rejected("closed".into()),
            ReceiptState::Rejected("closed".into()),
        ),
        (
            DeliveryOutcome::Uncertain("partial write".into()),
            ReceiptState::Uncertain("partial write".into()),
        ),
    ] {
        let mut controller = Controller::new();
        let prepared = controller
            .adapter
            .admit(
                ChatIntent::Send {
                    text: "Synthetic".into(),
                    images: vec![],
                },
                Admission {
                    authority: session::State {
                        target: controller.target.clone(),
                        control: session::TurnControl::Harness,
                        task_live: false,
                        last_tab: false,
                    },
                    config: gitterm_core::chat::types::AgentBackendConfig::Claude {
                        model: String::new(),
                        permission_mode: Some("default".into()),
                        effort: None,
                    },
                    process_running: true,
                    just_spawned: false,
                    message_id: "synthetic".into(),
                },
            )
            .unwrap();
        let id = prepared.id();
        let correlation = CommandCorrelation(42);
        controller.correlations.insert(correlation, id);
        controller
            .adapter
            .execute(prepared, &controller.target, now_ms(), |_| Ok(()));
        let source = controller.source.clone();
        let update = controller
            .apply_runtime_outcome(
                &source,
                RuntimeEvent::CommandOutcome {
                    correlation,
                    outcome,
                },
            )
            .unwrap();
        assert_eq!(update.receipts[0].id, id);
        assert_eq!(update.receipts[0].state, expected);
        assert_eq!(controller.adapter.receipt(id).unwrap().state, expected);
        assert!(
            controller
                .adapter
                .delivery(id, &controller.target, AdapterOutcome::Written)
                .is_none()
        );
        assert!(
            controller
                .apply_runtime_outcome(
                    &source,
                    RuntimeEvent::CommandOutcome {
                        correlation,
                        outcome: DeliveryOutcome::Written
                    }
                )
                .is_none()
        );
        let stale = source;
        controller.source = controller.adapter.begin_runtime(controller.target.clone());
        assert!(
            controller
                .apply_runtime_outcome(
                    &stale,
                    RuntimeEvent::CommandOutcome {
                        correlation,
                        outcome: DeliveryOutcome::Written
                    }
                )
                .is_none()
        );
    }
}

#[tokio::test]
async fn fake_process_rejected_and_partial_write_outcomes_reach_adapter() {
    for partial in [false, true] {
        let (dir, preview) = fixture();
        let python = std::process::Command::new("python3")
            .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
            .output()
            .unwrap();
        assert!(python.status.success());
        let body = include_str!("../../../../../tests/claude-process/preview_outcomes.py")
            .replacen(
                "#!/usr/bin/env python3",
                &format!("#!{}", String::from_utf8(python.stdout).unwrap().trim()),
                1,
            );
        let program = script(dir.path(), "fake-outcomes", &body);
        let provider = Arc::new(Provider::fixture(preview, &program).unwrap());
        let cwd = dir.path().join("clone");
        independent_clone(&cwd);
        if partial {
            std::fs::write(cwd.join("partial-mode"), b"").unwrap();
        }
        let (runtime, mut events) = provider.fake_start(cwd, vec![]).await.unwrap().unwrap();
        let mut controller = Controller::new();
        controller.runtime = Some(runtime);
        while !controller.ready {
            let event = tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
                .await
                .unwrap()
                .unwrap();
            if let RuntimeEvent::Harness(HarnessEvent::Error(error)) = &event {
                panic!("{error}");
            }
            let source = controller.source.clone();
            controller.apply_runtime_outcome(&source, event);
        }
        let intent = if partial {
            ChatIntent::Send {
                text: "x".repeat(4 * 1024 * 1024),
                images: vec![],
            }
        } else {
            // The pane saw a request which the runner no longer owns.
            event(
                &mut controller,
                request(
                    "already-gone",
                    RuntimeRequestKind::Permission {
                        tool_name: "Write".into(),
                        input: serde_json::json!({}),
                        suggestions: vec![],
                        decision_reason: None,
                    },
                ),
            );
            ChatIntent::Permission {
                request_id: "already-gone".into(),
                decision: PermissionDecision::Deny {
                    reason: String::new(),
                },
            }
        };
        let receipt = controller.dispatch(bound(&controller, intent)).0;
        assert_eq!(receipt.state, ReceiptState::ChannelAccepted);
        let delivered = loop {
            let next = tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
                .await
                .unwrap()
                .unwrap();
            let source = controller.source.clone();
            if let Some(update) = controller.apply_runtime_outcome(&source, next)
                && let Some(receipt) = update
                    .receipts
                    .into_iter()
                    .find(|next| next.id == receipt.id)
            {
                break receipt;
            }
        };
        if partial {
            assert!(matches!(delivered.state, ReceiptState::Uncertain(_)));
        } else {
            assert!(matches!(delivered.state, ReceiptState::Rejected(_)));
        }
        assert_eq!(controller.adapter.receipt(receipt.id), Some(&delivered));
        let runtime = controller.runtime.as_mut().unwrap();
        let _ = runtime.send(HarnessCommand::Shutdown);
        runtime.completed().await.unwrap();
    }
}

#[test]
fn mode_picker_rejects_unoffered_stopped_or_uncorrelated_sessions() {
    use gitterm_core::chat::types::SettingChange;
    let mut controller = Controller::new();
    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    controller.runtime = Some(Session::from_port(sender, true).into());
    controller.ready = true;
    for mode in ["forged", "bypassPermissions"] {
        let (receipt, _) = controller.dispatch(ChatIntent::ChangeSetting {
            change: SettingChange::Mode(mode.into()),
        });
        assert!(
            matches!(receipt.state, ReceiptState::Rejected(ref reason) if reason == "This setting is not offered by the provider")
        );
        assert!(commands.try_recv().is_err());
    }
    let (receipt, _) = controller.dispatch(ChatIntent::ChangeSetting {
        change: SettingChange::Mode("plan".into()),
    });
    assert!(
        matches!(receipt.state, ReceiptState::Rejected(ref reason) if reason.contains("correlated writes require"))
    );
    assert!(controller.adapter.state().pending_change().is_none());
    controller.ready = false;
    let (receipt, _) = controller.dispatch(ChatIntent::ChangeSetting {
        change: SettingChange::Mode("plan".into()),
    });
    assert!(matches!(receipt.state, ReceiptState::Rejected(_)));
    assert!(commands.try_recv().is_err());
}

#[test]
fn finds_claude_in_home_local_bin_when_finder_path_lacks_it() {
    let dir = tempfile::tempdir_in("/private/tmp").unwrap();
    let home = dir.path().join("home");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("claude"), "#!/bin/sh\n").unwrap();
    // A Finder/Dock launch gets only the system folders on PATH.
    let finder_path = Some(std::ffi::OsString::from("/usr/bin:/bin:/usr/sbin:/sbin"));
    assert_eq!(
        find_claude(finder_path.clone(), Some(home.clone())).unwrap(),
        bin.join("claude")
    );
    // An earlier PATH entry still wins.
    let first = dir.path().join("first");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::write(first.join("claude"), "#!/bin/sh\n").unwrap();
    let path = std::env::join_paths([first.clone(), PathBuf::from("/usr/bin")]).unwrap();
    assert_eq!(
        find_claude(Some(path), Some(home)).unwrap(),
        first.join("claude")
    );
    // Relative HOME is ignored.
    assert!(
        find_claude(finder_path, Some(PathBuf::from("relative-home")))
            .map(|found| found.is_absolute())
            .unwrap_or(true)
    );
}

#[test]
fn preview_refuses_forged_bound_remember_before_any_writer() {
    let mut controller = Controller::new();
    event(
        &mut controller,
        request(
            "remember",
            RuntimeRequestKind::Permission {
                tool_name: "Read".into(),
                input: serde_json::json!({}),
                suggestions: vec![serde_json::json!({"destination":"localSettings"})],
                decision_reason: None,
            },
        ),
    );
    let intent = bound(
        &controller,
        ChatIntent::Permission {
            request_id: "remember".into(),
            decision: PermissionDecision::AllowAlways {
                suggestion: serde_json::json!({"destination":"localSettings"}),
            },
        },
    );
    let (receipt, _) = controller.dispatch(intent);
    assert_eq!(
        receipt.state,
        ReceiptState::Rejected("Allow and remember · not available in preview".into())
    );
}

#[gpui::test]
fn shell_hookup_reports_chat_identity_and_actual_working_state(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (dir, preview) = fixture();
    let saved = SavedChat {
        uid: "hosted-uid".into(),
        cwd: dir.path().to_owned(),
        provider: preview.provider(),
        session_id: Some("provider-id".into()),
        records: vec![],
    };
    let (pane, cx) = cx
        .add_window_view(|window, cx| ChatPane::history(RuntimeShutdown::new(), saved, window, cx));
    pane.update(cx, |pane, _| {
        assert!(pane.matches_chat("hosted-uid"));
        assert!(pane.matches_chat("provider-id"));
        assert!(!pane.matches_chat("another-chat"));
        assert!(!pane.is_working());
        let source = pane.controller.source.clone();
        pane.controller
            .apply_runtime_outcome(
                &source,
                RuntimeEvent::Harness(HarnessEvent::TurnStarted {
                    session_id: None,
                    model: None,
                }),
            )
            .unwrap();
        assert!(pane.is_working());
        pane.controller
            .apply_runtime_outcome(
                &source,
                RuntimeEvent::Harness(HarnessEvent::TurnCompleted {
                    status: gitterm_core::chat::types::TurnStatus::Completed,
                    usage: serde_json::json!({}),
                    cost_usd: None,
                    rate_limit: None,
                }),
            )
            .unwrap();
        assert!(!pane.is_working());
    });
}

#[gpui::test]
fn received_turn_end_preserves_rate_limit_observation(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.update(gpui_component::init);
    let (dir, preview) = fixture();
    let saved = SavedChat {
        uid: "limit-chat".into(),
        cwd: dir.path().to_owned(),
        provider: preview.provider(),
        session_id: Some("provider-id".into()),
        records: vec![],
    };
    let (pane, cx) = cx
        .add_window_view(|window, cx| ChatPane::history(RuntimeShutdown::new(), saved, window, cx));
    let readings = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    cx.update(|_, cx| {
        let readings = readings.clone();
        cx.subscribe(&pane, move |_, event: &TurnEnded, _| {
            readings.borrow_mut().push(event.0.clone());
        })
        .detach();
    });
    let reading = gitterm_core::chat::types::RateLimitReading {
        observed_at: 1234,
        info: serde_json::json!({"status": "rejected", "rateLimitType": "five_hour"}),
    };
    pane.update(cx, |pane, cx| {
        let source = pane.runtime_source();
        pane.receive_runtime_event(
            &source,
            RuntimeEvent::Harness(HarnessEvent::TurnStarted {
                session_id: None,
                model: None,
            }),
            cx,
        );
        pane.receive_runtime_event(
            &source,
            RuntimeEvent::Harness(HarnessEvent::TurnCompleted {
                status: gitterm_core::chat::types::TurnStatus::Completed,
                usage: serde_json::json!({}),
                cost_usd: None,
                rate_limit: Some(reading.clone()),
            }),
            cx,
        );
        assert!(!pane.is_working());
    });
    assert_eq!(*readings.borrow(), vec![Some(reading)]);
}

#[tokio::test]
async fn fake_process_picker_requests_acknowledge_and_reject_without_sticking() {
    use gitterm_core::chat::types::SettingChange;
    let (dir, preview) = fixture();
    let python = std::process::Command::new("python3")
        .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(python.status.success());
    let program = format!(
        r##"#!{}
import json, sys, os
if sys.argv[1:] == ['--help']:
    print('  --restricted\n  --strict-mcp-config\n  --safe-mode\n  --permission-mode <mode> (choices: "manual")')
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status', '--json']:
    print(json.dumps({{'fixture_signed_in':True,'fixture_method':'fixture_personal','fixture_plan':'fixture_pro','fixture_root':os.environ['CLAUDE_CONFIG_DIR'],'fixture_provider':'fixture_first_party'}}))
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status']:
    print(json.dumps({{'authMethod':'claude.ai', 'configDirectory':os.environ['CLAUDE_CONFIG_DIR']}}))
    sys.exit(0)
def read(): return json.loads(sys.stdin.readline())
def reply(request, body=None, error=None):
    response = {{'subtype':'error' if error else 'success', 'request_id':request['request_id']}}
    if error: response['error'] = error
    else: response['response'] = body or {{}}
    print(json.dumps({{'type':'control_response','response':response}}), flush=True)
init = read()
reply(init, {{'current_permission_mode':'default', 'models':[{{'value':'default','displayName':'Default','supportsEffort':True}},{{'value':'sonnet','displayName':'Sonnet','supportsEffort':True,'supportedEffortLevels':['low','high']}}]}})
model = read()
assert model['request'] == {{'subtype':'set_model','model':'sonnet'}}
reply(model)
effort = read()
assert effort['request'] == {{'subtype':'apply_flag_settings','settings':{{'effortLevel':'high'}}}}
reply(effort, error='fixture refused high')
effort = read()
assert effort['request'] == {{'subtype':'apply_flag_settings','settings':{{'effortLevel':'low'}}}}
reply(effort)
confirm = read()
assert confirm['request']['subtype'] == 'get_settings'
reply(confirm, {{'effective':{{'effortLevel':'low'}},'sources':[{{'source':'flagSettings','settings':{{'effortLevel':'low'}}}}], 'applied':{{'effort':'low'}}}})
mode = read()
assert mode['request'] == {{'subtype':'set_permission_mode','mode':'plan'}}
reply(mode, {{'mode':'plan'}})
assert not sys.stdin.read()
"##,
        String::from_utf8(python.stdout).unwrap().trim()
    );
    let fake = script(dir.path(), "fake-picker-claude", &program);
    let provider = Arc::new(Provider::fixture(preview, &fake).unwrap());
    let cwd = dir.path().join("checkout");
    independent_clone(&cwd);
    let (runtime, mut events) = provider.fake_start(cwd, vec![]).await.unwrap().unwrap();
    let mut controller = Controller::new();
    controller.runtime = Some(runtime);
    let source = controller.source.clone();
    let mut stage = 0;
    let mut rejection_message = false;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
            .await
            .unwrap()
            .unwrap();
        let change = match &event {
            RuntimeEvent::Harness(HarnessEvent::Ready { .. }) => {
                stage = 1;
                Some(SettingChange::Model("sonnet".into()))
            }
            RuntimeEvent::Harness(HarnessEvent::ModelChanged(value)) if stage == 1 => {
                assert_eq!(value, "sonnet");
                stage = 2;
                Some(SettingChange::Effort(Some("high".into())))
            }
            RuntimeEvent::Harness(HarnessEvent::SettingRejected { requested }) => {
                assert_eq!(requested, &SettingChange::Effort(Some("high".into())));
                assert_eq!(
                    controller
                        .adapter
                        .state()
                        .acknowledged
                        .effort
                        .as_ref()
                        .unwrap()
                        .effort,
                    None
                );
                stage = 3;
                Some(SettingChange::Effort(Some("low".into())))
            }
            RuntimeEvent::Harness(HarnessEvent::Error(message)) => {
                assert_eq!(
                    message,
                    "Claude did not change the effort to high: fixture refused high"
                );
                rejection_message = true;
                None
            }
            RuntimeEvent::Harness(HarnessEvent::EffortChanged { effort, .. }) if stage == 3 => {
                assert_eq!(effort.as_deref(), Some("low"));
                stage = 4;
                Some(SettingChange::Mode("plan".into()))
            }
            RuntimeEvent::Harness(HarnessEvent::PermissionModeChanged(value)) if stage == 4 => {
                assert_eq!(value, "plan");
                stage = 5;
                None
            }
            RuntimeEvent::Harness(HarnessEvent::ProcessExited { code }) => {
                assert_eq!(*code, Some(0));
                break;
            }
            _ => None,
        };
        controller.apply_runtime_outcome(&source, event);
        if let Some(change) = change {
            let (receipt, _) = controller.dispatch(ChatIntent::ChangeSetting { change });
            assert_eq!(receipt.state, ReceiptState::ChannelAccepted);
        }
        if stage == 5 {
            assert!(rejection_message);
            assert!(controller.adapter.state().pending_change().is_none());
            assert_eq!(
                controller.adapter.state().acknowledged.model.as_deref(),
                Some("sonnet")
            );
            assert_eq!(
                controller.adapter.state().acknowledged.mode.as_deref(),
                Some("plan")
            );
            assert_eq!(
                controller
                    .adapter
                    .state()
                    .acknowledged
                    .effort
                    .as_ref()
                    .unwrap()
                    .effort
                    .as_deref(),
                Some("low")
            );
            controller
                .runtime
                .as_ref()
                .unwrap()
                .send(HarnessCommand::Shutdown)
                .unwrap();
            stage = 6;
        }
    }
    assert_eq!(stage, 6);
    controller
        .runtime
        .as_mut()
        .unwrap()
        .completed()
        .await
        .unwrap();
}

/// H5b B6: a fake `claude` that passes the gate, records its argv and env at
/// launch, answers initialize and exits when stdin closes.
fn recorded_launch(
    dir: &Path,
    preview: Arc<Preview>,
    mcp_servers: Vec<gitterm_core::harness::claude::ClaudeMcpServer>,
) -> (Vec<String>, serde_json::Map<String, serde_json::Value>) {
    let python = std::process::Command::new("python3")
        .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(python.status.success());
    let fake = script(
        dir,
        "fake-recording-claude",
        &format!(
            r##"#!{}
import json, sys, os
from pathlib import Path
if sys.argv[1:] == ['--help']:
    print('  --restricted\n  --strict-mcp-config\n  --safe-mode\n  --permission-mode <mode> (choices: "manual")')
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status', '--json']:
    print(json.dumps({{'fixture_signed_in':True,'fixture_method':'fixture_personal','fixture_plan':'fixture_pro','fixture_root':os.environ['CLAUDE_CONFIG_DIR'],'fixture_provider':'fixture_first_party'}}))
    sys.exit(0)
if sys.argv[1:] == ['auth', 'status']:
    print(json.dumps({{'authMethod':'claude.ai','configDirectory':os.environ['CLAUDE_CONFIG_DIR']}}))
    sys.exit(0)
Path('launch.json').write_text(json.dumps({{'env':dict(os.environ), 'args':sys.argv[1:]}}))
init = json.loads(sys.stdin.readline())
print(json.dumps({{'type':'control_response','response':{{'subtype':'success','request_id':init['request_id'],'response':{{'models':[]}}}}}}), flush=True)
sys.stdin.read()
"##,
            String::from_utf8(python.stdout).unwrap().trim()
        ),
    );
    let provider = Arc::new(Provider::fixture(preview, &fake).unwrap());
    let cwd = dir.join("checkout");
    independent_clone(&cwd);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (mut runtime, mut events) = provider
                .fake_start(cwd.clone(), mcp_servers)
                .await
                .unwrap()
                .unwrap();
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(30), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    RuntimeEvent::Harness(HarnessEvent::Ready { .. }) => break,
                    RuntimeEvent::Harness(HarnessEvent::Error(error)) => {
                        panic!("fake runtime: {error}")
                    }
                    RuntimeEvent::Harness(HarnessEvent::ProcessExited { .. }) => {
                        panic!("fake claude exited before Ready")
                    }
                    _ => {}
                }
            }
            runtime.send(HarnessCommand::Shutdown).unwrap();
            runtime.completed().await.unwrap();
        });
    let launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(cwd.join("launch.json")).unwrap()).unwrap();
    let args = serde_json::from_value(launch["args"].clone()).unwrap();
    let serde_json::Value::Object(env) = launch["env"].clone() else {
        panic!("recorded env is not an object");
    };
    (args, env)
}

/// The fixed preview argv, with `mcp` between the base flags and the fence.
fn preview_argv(mcp: &[String]) -> Vec<String> {
    [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--permission-prompt-tool",
        "stdio",
        "--include-partial-messages",
        "--no-chrome",
        "--permission-mode",
        "default",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(mcp.iter().cloned())
    .chain(["--restricted", "--strict-mcp-config", "--safe-mode"].map(str::to_owned))
    .collect()
}

/// A running preview task host on the fixture's preview root (Iced's store
/// stands in under the protected production root and is absent).
fn start_host(
    cx: &mut gpui::TestAppContext,
    dir: &Path,
    preview: &Arc<Preview>,
) -> gpui::Entity<crate::task_host::TaskHostOwner> {
    let (sender, receiver) = gitterm_core::task_commands::runtime::command_channel();
    let config = crate::task_host::HostConfig {
        roots: preview.clone(),
        iced_config: dir.join("production"),
        ingress: crate::task_host::Ingress::Channel(sender, receiver),
    };
    let owner = cx
        .update(|cx| crate::task_host::TaskHostOwner::start(config, cx))
        .unwrap();
    cx.update(|cx| cx.set_global(crate::task_host::GpuiTaskHost(owner.clone())));
    owner
}

/// A chat launched against the running host, as `ChatPane::new` does it.
struct HostedLaunch {
    caller: String,
    task_endpoint: String,
    task_token: String,
    browser_endpoint: String,
    browser_token: String,
    args: Vec<String>,
    env: serde_json::Map<String, serde_json::Value>,
    fixed: std::collections::BTreeMap<String, String>,
}
fn hosted_launch(cx: &mut gpui::TestAppContext) -> HostedLaunch {
    use gitterm_core::task_commands::mcp_protocol::{BROWSER_MCP_TOKEN_ENV, BROWSER_MCP_URL_ENV};
    use gitterm_core::task_mcp::{TASK_MCP_TOKEN_ENV, TASK_MCP_URL_ENV};
    cx.background_executor.allow_parking();
    let (dir, preview) = fixture();
    let owner = start_host(cx, dir.path(), &preview);
    let (task_endpoint, browser_endpoint) = owner.read_with(cx, |owner, _| {
        (
            owner.task_endpoint().unwrap(),
            owner.browser_endpoint().unwrap(),
        )
    });
    let caller = Controller::new().target.session_uid;
    let servers = cx.update(|cx| mcp_servers(&caller, cx));
    let [task, browser] = &servers[..] else {
        panic!("expected the task and browser servers: {servers:?}");
    };
    let token = |server: &gitterm_core::harness::claude::ClaudeMcpServer, env: &str| {
        let token = server
            .env
            .iter()
            .find(|(key, _)| key == env)
            .map(|(_, value)| value.clone())
            .unwrap();
        assert!(!token.is_empty());
        token
    };
    let (task_token, browser_token) = (
        token(task, TASK_MCP_TOKEN_ENV),
        token(browser, BROWSER_MCP_TOKEN_ENV),
    );
    assert_ne!(task_token, browser_token);
    assert_eq!(task.public_env, [TASK_MCP_URL_ENV]);
    assert_eq!(browser.public_env, [BROWSER_MCP_URL_ENV]);
    let fixed = Provider::fixture(preview.clone(), Path::new("/fake/claude"))
        .unwrap()
        .spec
        .environment()
        .iter()
        .map(|(k, v)| {
            (
                k.to_str().unwrap().to_owned(),
                v.to_str().unwrap().to_owned(),
            )
        })
        .collect();
    let (args, env) = recorded_launch(dir.path(), preview, servers);
    owner.update(cx, |owner, _| owner.shutdown());
    HostedLaunch {
        caller,
        task_endpoint,
        task_token,
        browser_endpoint,
        browser_token,
        args,
        env,
        fixed,
    }
}

#[gpui::test]
fn chat_argv_has_configs_not_token(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    use gitterm_browser::browser_mcp::BROWSER_TOOL_ACCESS;
    use gitterm_core::preview::service::BrowserAccess;
    let launch = hosted_launch(cx);
    let tasks = serde_json::json!({"mcpServers": {"gitterm_tasks": {
        "type": "http",
        "url": format!("{}?caller={}", launch.task_endpoint, launch.caller),
        "headers": {"Authorization": "Bearer ${GITTERM_V6_TASK_MCP_TOKEN}"},
    }}});
    let browser = serde_json::json!({"mcpServers": {"gitterm_browser": {
        "type": "http",
        "url": format!("{}?caller={}", launch.browser_endpoint, launch.caller),
        "headers": {"Authorization": "Bearer ${GITTERM_V6_BROWSER_MCP_TOKEN}"},
    }}});
    // Only the read tools are pre-approved; the server refuses the rest.
    let browser_reads = BROWSER_TOOL_ACCESS
        .iter()
        .filter(|(_, access)| *access == BrowserAccess::Read)
        .map(|(tool, _)| format!("mcp__gitterm_browser__{tool}"))
        .collect::<Vec<_>>()
        .join(",");
    // One config and one allow entry per server are added; the fence, the
    // default permission mode and every other flag stay as they were.
    assert_eq!(
        launch.args,
        preview_argv(&[
            format!("--mcp-config={tasks}"),
            "--allowedTools=mcp__gitterm_tasks".into(),
            format!("--mcp-config={browser}"),
            format!("--allowedTools={browser_reads}"),
        ])
    );
    for token in [&launch.task_token, &launch.browser_token] {
        assert!(launch.args.iter().all(|arg| !arg.contains(token.as_str())));
    }
}

#[gpui::test]
fn chat_env_has_token_and_caller_url(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let launch = hosted_launch(cx);
    assert_eq!(
        launch.env["GITTERM_V6_TASK_MCP_TOKEN"],
        launch.task_token.as_str()
    );
    assert_eq!(
        launch.env["GITTERM_V6_TASK_MCP_URL"],
        format!("{}?caller={}", launch.task_endpoint, launch.caller).as_str()
    );
    assert_eq!(
        launch.env["GITTERM_V6_BROWSER_MCP_TOKEN"],
        launch.browser_token.as_str()
    );
    assert_eq!(
        launch.env["GITTERM_V6_BROWSER_MCP_URL"],
        format!("{}?caller={}", launch.browser_endpoint, launch.caller).as_str()
    );
    // The isolated HOME/config/temp environment is unchanged; each MCP
    // server adds exactly its two keys. The child process itself may add
    // LC_CTYPE (Python's locale coercion) and __CF_USER_TEXT_ENCODING
    // (macOS CoreFoundation); neither comes from the launch.
    for (key, value) in &launch.fixed {
        assert_eq!(launch.env[key], value.as_str(), "{key}");
    }
    let mut added: Vec<_> = launch
        .env
        .keys()
        .filter(|key| {
            !launch.fixed.contains_key(*key)
                && !["LC_CTYPE", "__CF_USER_TEXT_ENCODING"].contains(&key.as_str())
        })
        .collect();
    added.sort();
    assert_eq!(
        added,
        [
            "GITTERM_V6_BROWSER_MCP_TOKEN",
            "GITTERM_V6_BROWSER_MCP_URL",
            "GITTERM_V6_TASK_MCP_TOKEN",
            "GITTERM_V6_TASK_MCP_URL",
        ]
    );
}

#[gpui::test]
fn chat_caller_is_target_uid(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    let launch = hosted_launch(cx);
    let configs: Vec<serde_json::Value> = launch
        .args
        .iter()
        .filter_map(|arg| arg.strip_prefix("--mcp-config="))
        .map(|config| serde_json::from_str(config).unwrap())
        .collect();
    assert_eq!(configs.len(), 2);
    let urls = [
        configs[0]["mcpServers"]["gitterm_tasks"]["url"].as_str(),
        configs[1]["mcpServers"]["gitterm_browser"]["url"].as_str(),
        launch.env["GITTERM_V6_TASK_MCP_URL"].as_str(),
        launch.env["GITTERM_V6_BROWSER_MCP_URL"].as_str(),
    ];
    for url in urls {
        let query = url.unwrap().split_once('?').map(|(_, query)| query);
        assert_eq!(
            gitterm_core::task_mcp::caller_from_query(query).as_deref(),
            Some(launch.caller.as_str())
        );
    }
}

#[gpui::test]
fn chat_without_host_launches_without_mcp(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    let (dir, preview) = fixture();
    let caller = Controller::new().target.session_uid;
    let servers = cx.update(|cx| mcp_servers(&caller, cx));
    assert!(servers.is_empty());
    let (args, env) = recorded_launch(dir.path(), preview, servers);
    assert_eq!(args, preview_argv(&[]));
    assert!(!env.keys().any(|key| {
        key.starts_with("GITTERM_V6_TASK_MCP") || key.starts_with("GITTERM_V6_BROWSER_MCP")
    }));
}

#[test]
fn folder_refusal_shows_only_the_clone_reason_not_sign_in() {
    let (dir, preview) = fixture();
    let provider = Arc::new(Provider::fixture(preview, Path::new("/fake/claude")).unwrap());
    let cwd = dir.path().join("plain");
    std::fs::create_dir(&cwd).unwrap();
    let Err(error) = super::start_runtime(&provider, cwd, vec![]) else {
        panic!("a plain folder must be refused");
    };
    let text = format!("Claude unavailable: {error:#}");
    assert!(text.contains("independent clone"), "{text}");
    assert!(!text.contains("Sign in"), "{text}");
    assert!(!text.contains("/login"), "{text}");
}

#[test]
fn message_ids_are_fresh_uuids_even_for_the_same_chat_after_a_restart() {
    // A restarted app resumes the same chat with a new controller; reusing an
    // id Claude already has makes it drop the message.
    let before = Controller::new();
    let mut after = Controller::new();
    after.target = before.target.clone();
    let first = before.next_message_id();
    let again = after.next_message_id();
    assert_ne!(first, again);
    assert_ne!(first, before.next_message_id());
    for id in [&first, &again] {
        assert!(uuid::Uuid::parse_str(id).is_ok(), "{id} is not a UUID");
    }
}

#[gpui::test]
fn facts_capture_uses_the_leased_task_host(cx: &mut gpui::TestAppContext) {
    let _test_app = crate::test_app::Cleanup::new(cx);
    cx.background_executor.allow_parking();
    cx.update(gpui_component::init);
    let (dir, preview) = fixture();
    let owner = start_host(cx, dir.path(), &preview);
    let services = gitterm_core::preview::service::ServiceContext::production(
        &dir.path().join("live"),
        "facts-test",
    )
    .unwrap();
    let saved = SavedChat {
        uid: "facts-caller".into(),
        cwd: dir.path().into(),
        provider: preview.provider(),
        session_id: Some("facts-chat".into()),
        records: vec![],
    };
    let (pane, _) = cx.add_window_view(|window, cx| {
        let mut pane = ChatPane::history(RuntimeShutdown::new(), saved, window, cx);
        pane.controller.live = true;
        pane.live_tab = Some(resume::LiveTab {
            services,
            workspace_name: "Facts".into(),
            workspace_uid: None,
            workspace_dir: dir.path().display().to_string(),
            location: None,
            legacy_session: None,
            tab: resume::tab(dir.path(), "facts-caller".into(), Some("facts-chat".into())),
        });
        pane.controller.chat_facts.request_catch_up();
        pane
    });
    owner.update(cx, |owner, cx| {
        pane.update(cx, |pane, cx| {
            // This capture also runs synchronously after a delivery prompt.
            assert!(pane.chat_facts_job(true, Some(owner), cx).is_some());
        });
    });
}
