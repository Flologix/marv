//! The wait scene (marv-rs, not in Marv): while a reply is awaited, a flying saucer (a gold cap on a teal disc) flies
//! through an asteroid field under the waiting line, in place of the model's reasoning, zapping the rocks in its
//! lane; and the waiting line's default label turns over Marv's own words, with a highlight sweeping across it.
//!
//! - **A pure function of the time waited.** Every rock, star, beam and burst is placed by the frame number
//!   (`waited / SPINNER_MS`), so the scene keeps no state, needs no timer of its own (the spinner's deadline already
//!   wakes the loop each frame) and costs nothing once the wait is over.
//! - **Out of the way.** Only before the reply's text starts (the text is what the user waits for), only on a
//!   terminal at least [`MIN_WIDTH`] wide, and never with `MARV_WAIT_ANIMATION=off`.
//! - **Words are flavour, never news.** Only the plain "Thinking…" label turns over: a real label (compacting, a
//!   tool being written, what the session waits for) is shown as it is.

use std::time::Duration;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::theme;
use super::thinking_view::SPINNER_MS;

/// The narrowest terminal the scene is drawn on.
pub const MIN_WIDTH: u16 = 50;
/// The widest the scene gets: wider, and the rocks take too long to cross.
pub const MAX_SCENE_WIDTH: usize = 72;
/// The scene's height, in rows.
pub const HEIGHT: usize = 3;
/// The label every wait starts with; only it turns over.
pub const DEFAULT_LABEL: &str = "Thinking…";
/// How long each word stays.
pub const WORD_MS: u128 = 3000;
/// What "Thinking…" turns into, in order; the first is the label itself.
pub const WORDS: [&str; 12] = [
    DEFAULT_LABEL,
    "Plotting a course…",
    "Reading the star charts…",
    "Dodging asteroids…",
    "Warming the thrusters…",
    "Consulting the mothership…",
    "Tracing the code…",
    "Charting the unknown…",
    "Calibrating the antennae…",
    "Zapping space rocks…",
    "Following the signal…",
    "Almost in orbit…",
];

/// A flying saucer: a cap on top, a wide disc, its rim underneath. Every row is [`SHIP_W`] wide.
const SHIP: [&str; HEIGHT] = ["   ▄▄   ", "▄▄████▄▄", " ▀▀▀▀▀▀ "];
const SHIP_W: usize = 8;
/// The row the saucer fires along, and the rocks it can hit fly in.
const LANE: usize = 1;
/// A burst's frames once a rock is hit.
const BURST: [char; 3] = ['*', '+', '·'];

/// Whether the scene is drawn: the terminal is wide enough and the user hasn't turned it off.
pub fn enabled(width: u16) -> bool {
    width >= MIN_WIDTH && !std::env::var("MARV_WAIT_ANIMATION").is_ok_and(|v| matches!(v.trim(), "off" | "0" | "false"))
}

fn frame(waited: Duration) -> usize {
    (waited.as_millis() / SPINNER_MS.as_millis()) as usize
}

/// The label to show: the plain default turns over [`WORDS`]; any other is the session's own and stays.
pub fn word(label: &str, waited: Duration) -> &str {
    if label != DEFAULT_LABEL {
        return label;
    }
    WORDS[(waited.as_millis() / WORD_MS) as usize % WORDS.len()]
}

/// `text` in the dim colour with a three-character highlight sweeping left to right (a pause between sweeps).
pub fn shimmer(text: &str, waited: Duration) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let at = (frame(waited) % (chars.len() + 10)) as isize - 2;
    let (dim, lit) = (Style::new().fg(theme::DIM), Style::new().fg(theme::ACCENT).add_modifier(Modifier::BOLD));
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_lit = false;
    for (i, c) in chars.into_iter().enumerate() {
        let is_lit = (i as isize - at).abs() <= 1;
        if is_lit != run_lit && !run.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut run), if run_lit { lit } else { dim }));
        }
        run_lit = is_lit;
        run.push(c);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, if run_lit { lit } else { dim }));
    }
    spans
}

/// A rock Marv can hit: it flies in along [`LANE`], is zapped at `hit` columns in and comes back every `period`
/// frames (a period is longer than the crossing, so the field has gaps).
struct Target {
    period: usize,
    phase: usize,
    hit: usize,
    look: char,
}

/// The scene `width` columns wide (at most [`MAX_SCENE_WIDTH`]) after `waited`: [`HEIGHT`] lines.
pub fn render(waited: Duration, width: u16) -> Vec<Line<'static>> {
    let w = (width as usize).saturating_sub(2).min(MAX_SCENE_WIDTH);
    let f = frame(waited);
    let mut grid = vec![vec![(' ', Style::new()); w]; HEIGHT];
    let put = |grid: &mut Vec<Vec<(char, Style)>>, row: usize, x: usize, c: char, style: Style| {
        if x >= SHIP_W && x < w {
            grid[row][x] = (c, style);
        }
    };
    let dim = Style::new().fg(theme::DIM);
    let rock = Style::new().fg(theme::CODE_BLOCK);
    let beam = Style::new().fg(theme::WARNING);
    let burst = Style::new().fg(theme::WARNING).add_modifier(Modifier::BOLD);

    // Stars drift left, the far rows slower.
    for row in 0..HEIGHT {
        let n = (w / 12).max(2);
        let cell = (w / n).max(1);
        for j in 0..n {
            // One star per stretch of the row, somewhere in it: spread out, never in clumps.
            let base = (j * cell + (j * 7919 + row * 104_729 + 13) % cell) % w.max(1);
            let x = (base + w * 8 - (f / (2 + row)) % w) % w.max(1);
            put(&mut grid, row, x, if (j + row) % 3 == 0 { '·' } else { '.' }, dim);
        }
    }
    // Rocks off the saucer's lane drift past at half speed, behind the saucer.
    for (row, phase, look) in [(0, 5, 'o'), (2, 31, 'O'), (0, 52, '@')] {
        let travel = w + 8;
        let x = w as isize - 1 - ((f / 2 + phase) % travel) as isize;
        if x >= 0 {
            put(&mut grid, row, x as usize, look, rock);
        }
    }
    // Rocks in the saucer's lane: the beam reaches out as one closes in, then a burst where it's hit.
    let span = w.saturating_sub(SHIP_W + 6).max(1);
    let targets = [
        Target { period: w + 14, phase: 0, hit: SHIP_W + 6 + span / 2, look: '@' },
        Target { period: w + 23, phase: w / 2, hit: SHIP_W + 6 + span / 4, look: 'O' },
        Target { period: w + 31, phase: w / 3, hit: SHIP_W + 6 + span * 3 / 4, look: 'o' },
    ];
    let mut zapped = 0;
    for t in &targets {
        let c = (f + t.phase) % t.period;
        zapped += (f + t.phase) / t.period;
        let x = w as isize - 1 - c as isize;
        let hit = t.hit as isize;
        if x > hit {
            put(&mut grid, LANE, x as usize, t.look, rock);
            if x - hit <= 4 {
                for bx in SHIP_W..x as usize {
                    if grid[LANE][bx].0 == ' ' || grid[LANE][bx].0 == '.' || grid[LANE][bx].0 == '·' {
                        put(&mut grid, LANE, bx, '─', beam);
                    }
                }
            }
        } else if let Some(&c) = BURST.get((hit - x) as usize) {
            put(&mut grid, LANE, t.hit, c, burst);
            if c == '*' {
                put(&mut grid, LANE - 1, t.hit, '\'', burst);
                put(&mut grid, LANE + 1, t.hit, '\'', burst);
            }
            if (hit - x) as usize + 1 == BURST.len() {
                zapped += 1;
            }
        }
    }
    // The tally, top right, once there is one.
    if zapped > 0 {
        let tally = format!(" {zapped} zapped");
        let start = w.saturating_sub(tally.chars().count());
        for (i, c) in tally.chars().enumerate() {
            put(&mut grid, 0, start + i, c, dim);
        }
    }
    // The cap in gold over the teal disc, so it reads as a saucer.
    let (cap, disc) = (Style::new().fg(theme::GRADIENT[5]), Style::new().fg(theme::ACCENT));
    grid.into_iter()
        .zip(SHIP)
        .enumerate()
        .map(|(i, (row, saucer))| {
            let mut spans = vec![Span::raw(" "), Span::styled(saucer, if i == 0 { cap } else { disc })];
            spans.extend(row.into_iter().skip(SHIP_W).map(|(c, style)| Span::styled(c.to_string(), style)));
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    fn at(frames: u64) -> Duration {
        Duration::from_millis(frames * SPINNER_MS.as_millis() as u64)
    }

    #[test]
    fn the_scene_is_three_rows_never_wider_than_the_terminal_with_the_saucer_on_the_left() {
        for width in [MIN_WIDTH, 80, 200] {
            for f in 0..400 {
                let rows = text(&render(at(f), width));
                assert_eq!(rows.len(), HEIGHT);
                for (row, saucer) in rows.iter().zip(SHIP) {
                    assert!(row.chars().count() <= width as usize, "{width}: {row:?}");
                    assert!(row.starts_with(&format!(" {saucer}")), "{row:?}");
                }
            }
        }
    }

    #[test]
    fn it_is_the_same_scene_for_the_same_wait_and_it_moves() {
        assert_eq!(text(&render(at(57), 90)), text(&render(at(57), 90)));
        assert_ne!(text(&render(at(57), 90)), text(&render(at(58), 90)));
    }

    #[test]
    fn rocks_in_the_saucers_lane_get_a_beam_then_a_burst_and_the_tally_counts_them() {
        let frames: Vec<Vec<String>> = (0..300).map(|f| text(&render(at(f), 90))).collect();
        assert!(frames.iter().any(|rows| rows[LANE].contains('─')), "a beam");
        assert!(frames.iter().any(|rows| rows[LANE].contains('*')), "a burst");
        assert!(frames.last().unwrap()[0].contains(" zapped"), "{:?}", frames.last());
        assert!(!frames[0][0].contains("zapped"), "no tally before the first hit");
    }

    #[test]
    fn only_the_default_label_turns_over_and_it_starts_as_itself() {
        assert_eq!(word(DEFAULT_LABEL, Duration::ZERO), DEFAULT_LABEL);
        assert_eq!(word(DEFAULT_LABEL, Duration::from_millis(WORD_MS as u64)), WORDS[1]);
        assert_eq!(word("Compacting the conversation…", Duration::from_secs(9)), "Compacting the conversation…");
        let all: std::collections::HashSet<_> =
            (0..WORDS.len() as u64).map(|i| word(DEFAULT_LABEL, Duration::from_millis(i * WORD_MS as u64))).collect();
        assert_eq!(all.len(), WORDS.len());
    }

    #[test]
    fn the_shimmer_keeps_the_text_and_lights_three_characters_at_most() {
        for f in 0..40 {
            let spans = shimmer("Plotting a course…", at(f));
            assert_eq!(spans.iter().map(|s| s.content.as_ref()).collect::<String>(), "Plotting a course…");
            let lit: usize = spans.iter().filter(|s| s.style.fg == Some(theme::ACCENT)).map(|s| s.content.chars().count()).sum();
            assert!(lit <= 3, "{f}: {lit}");
        }
    }

    #[test]
    fn the_cap_is_gold_and_the_disc_teal() {
        let lines = render(at(3), 80);
        assert_eq!(lines[0].spans[1].style.fg, Some(theme::GRADIENT[5]));
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::ACCENT));
        assert_eq!(lines[2].spans[1].style.fg, Some(theme::ACCENT));
    }

    #[test]
    fn narrow_terminals_get_no_scene() {
        assert!(!enabled(MIN_WIDTH - 1));
    }
}
