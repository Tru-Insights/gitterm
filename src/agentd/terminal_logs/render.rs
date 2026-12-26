use alacritty_terminal::{
    event::VoidListener,
    grid::Dimensions,
    index::{Column, Line, Point},
    term::{test::TermSize, Config, TermMode},
    vte::ansi::{Handler, PrivateMode, Processor},
    Term,
};

pub(in crate::agentd) const LOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_COLS: usize = 512;
const MAX_ROWS: usize = 512;
// Bound the view of pathological geometry and settings from the wire. A
// normal 200-column, 10,000-line view still receives its full history.
const MAX_HISTORY_CELLS: usize = 5_120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::agentd) struct Resize {
    pub offset: u64,
    pub cols: u16,
    pub rows: u16,
}

impl Resize {
    fn term_size(self) -> TermSize {
        TermSize::new(
            usize::from(self.cols).clamp(2, MAX_COLS),
            usize::from(self.rows).clamp(2, MAX_ROWS),
        )
    }
}

pub(in crate::agentd) struct Replay {
    pub bytes: Vec<u8>,
    pub offset: u64,
    pub resize: Vec<Resize>,
    pub alternate: bool,
}

#[derive(Default)]
struct FirstAlternate(Option<bool>);

impl Handler for FirstAlternate {
    fn set_private_mode(&mut self, mode: PrivateMode) {
        if mode.raw() == 1049 {
            self.0.get_or_insert(false);
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        if mode.raw() == 1049 {
            self.0.get_or_insert(true);
        }
    }
}

pub(super) struct Rendered {
    pub text: String,
    pub dropped: bool,
}

impl Replay {
    pub(super) fn render(self, history: usize) -> Rendered {
        let Self {
            bytes,
            mut offset,
            resize,
            alternate,
        } = self;
        let mut dropped = offset != 0;
        let bytes = if dropped {
            let skip = bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |position| position + 1);
            offset += skip as u64;
            &bytes[skip..]
        } else {
            &bytes
        };
        let widest = resize
            .iter()
            .map(|mark| mark.term_size().columns())
            .max()
            .unwrap_or(80);
        let mut sizes = resize.into_iter().peekable();
        // If earlier resize marks aged out, replay the prefix at the oldest
        // size we still know.
        let mut size = sizes
            .peek()
            .map_or_else(|| TermSize::new(80, 24), |mark| mark.term_size());
        while sizes.peek().is_some_and(|mark| mark.offset <= offset) {
            size = sizes.next().unwrap().term_size();
        }
        let history = history.min(MAX_HISTORY_CELLS / widest);
        // The extra row detects whether the configured limit lost text.
        let config = Config {
            scrolling_history: history + 1,
            ..Default::default()
        };
        let mut term = Term::new(config, &size, VoidListener);
        if dropped {
            let mut modes = FirstAlternate::default();
            let mut probe: Processor = Processor::new();
            // Only the first toggle matters for the alternate-screen seed.
            for chunk in bytes.chunks(1024) {
                probe.advance(&mut modes, chunk);
                if modes.0.is_some() {
                    break;
                }
            }
            probe.stop_sync(&mut modes);
            if modes.0.unwrap_or(alternate) {
                term.swap_alt();
            }
        }
        let mut parser: Processor = Processor::new();
        let mut position = 0;
        for mark in sizes {
            let index = (mark.offset - offset) as usize;
            parser.advance(&mut term, &bytes[position..index]);
            dropped |= term.history_size() > history;
            term.resize(mark.term_size());
            position = index;
        }
        parser.advance(&mut term, &bytes[position..]);
        parser.stop_sync(&mut term);
        let rows = term.history_size();
        dropped |= rows > history;
        let text = term.bounds_to_string(
            Point::new(Line(-(rows.min(history) as i32)), Column(0)),
            Point::new(term.bottommost_line(), term.last_column()),
        );
        if term.mode().contains(TermMode::ALT_SCREEN) {
            // The regular buffer may have reached its limit before the
            // application switched to the currently displayed screen.
            term.swap_alt();
            dropped |= term.history_size() > history;
        }
        Rendered { text, dropped }
    }
}
