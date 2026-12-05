#[test]
fn normal_chat_sources_do_not_render_fixture_or_capability_banners() {
    let sources = [
        include_str!("../view.rs"),
        include_str!("../composer.rs"),
        include_str!("../../../shell/src/chat.rs"),
    ];
    for source in sources {
        for banned in [
            "Claude preview ·",
            " rows{}",
            "Images, dictation, review/delegation cards",
            "Fresh local chat ·",
            "Replaying ·",
            "Settings unavailable in this preview",
        ] {
            assert!(!source.contains(banned), "chat still contains {banned}");
        }
    }
}
