//! Headless synthetic render regressions; never load a saved conversation.
use super::*;
use gpui::TestAppContext;

thread_local! {
    pub(crate) static BLOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FOLDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static MARKDOWN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn counts() -> (usize, usize, usize) {
    (BLOCKS.get(), FOLDS.get(), MARKDOWN.get())
}

fn transcript(turns: usize) -> Vec<Record> {
    let mut records = Vec::new();
    for mut record in tests::finished_turns(turns) {
        if let Entry::Harness(HarnessEvent::TextDelta(text)) = &mut record.entry {
            text.push_str(
                &"\n\n## Result\n\nA **synthetic** answer with `code` and a long explanation. "
                    .repeat(12),
            );
        }
        let started = matches!(
            record.entry,
            Entry::Harness(HarnessEvent::TurnStarted { .. })
        );
        let at_ms = record.at_ms;
        records.push(record);
        if started {
            records.push(Record {
                at_ms,
                entry: Entry::Harness(HarnessEvent::TextDelta(
                    "Checking **markdown** and `code` before the tools.".into(),
                )),
            });
        }
    }
    records
}

#[gpui::test]
fn noop_frames_reuse_large_transcript_derivations(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(transcript(3_000), cx);
    tests::draw(cx);
    let before = counts();
    assert!(before.0 > 0 && before.1 > 0 && before.2 > 0);
    for _ in 0..20 {
        chat.update(cx, |_, cx| cx.notify());
        tests::draw(cx);
    }
    assert_eq!(counts(), before);
    chat.update(cx, |view, cx| {
        view.append_event(HarnessEvent::TextDelta("\nChanged **source**.".into()), cx);
    });
    tests::draw(cx);
    let changed = counts();
    assert!(changed.0 > before.0 && changed.1 > before.1);
    chat.update(cx, |_, cx| cx.notify());
    tests::draw(cx);
    assert_eq!(
        counts(),
        changed,
        "the changed source must then be retained"
    );
}

#[gpui::test]
fn composer_typing_reuses_long_transcript_derivations(cx: &mut TestAppContext) {
    let (chat, cx) = tests::setup(transcript(3_000), cx);
    tests::draw(cx);
    chat.update_in(cx, |view, window, cx| {
        view.set_intent_callback(Rc::new(|_, _| Receipt::rejected("synthetic")), cx);
        view.set_read_only(None, cx);
        view.composer
            .update(cx, |input, cx| input.focus(window, cx));
    });
    tests::draw(cx);
    let before = counts();
    let anchor = chat.read_with(cx, |view, cx| view.scroller.read(cx).logical_scroll_top());
    for _ in 0..20 {
        cx.simulate_input("x");
        // Explicit invalidation also exercises ChatView::render when the input
        // implementation can paint its own subtree without a parent render.
        chat.update(cx, |_, cx| cx.notify());
        tests::draw(cx);
    }
    assert_eq!(
        counts(),
        before,
        "typing must not regroup or parse the transcript"
    );
    chat.read_with(cx, |view, cx| {
        assert_eq!(
            view.composer.read(cx).value().as_str(),
            "xxxxxxxxxxxxxxxxxxxx"
        );
        assert_eq!(view.scroller.read(cx).logical_scroll_top(), anchor);
    });
}
