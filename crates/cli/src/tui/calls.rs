//! The Tool outputs overlay: agents' calls of data tools, and what the selected
//! one's command says as it says it, where a login's address would be.

use ratatui::{
    Frame,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};
use sanic_core::{
    label::{clean_output, clean_text},
    pr::PrKey,
};
use sanic_runner::outputs::{Going, Heard, Outputs, Stage};
use sanic_store::CallOnRecord;
use tracing::warn;

/// How many calls the overlay lists, newest first.
pub const MAX_CALLS: u32 = 50;
/// The most rows of the screen that the list takes.
const LIST_ROWS: usize = 8;

/// What the overlay wants done after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Handled; stay open.
    Open,
    Close,
    Quit,
    /// Open the dashboard's page of them.
    Dashboard,
    /// Open the selected call's PR on GitHub.
    GitHub(PrKey),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallsView {
    calls: Vec<CallOnRecord>,
    going: Vec<Going>,
    /// The selected call; `None` stays on the newest.
    cursor: Option<i64>,
    /// What the call with this row has said, `None` if it can't be read.
    heard: Option<(i64, Option<Heard>)>,
    /// How many lines up from the end of it you've gone.
    up: usize,
}

impl CallsView {
    /// Takes the calls as they are now.
    pub fn update(&mut self, calls: Vec<CallOnRecord>, going: Vec<Going>) {
        self.calls = calls;
        self.going = going;
        // Another attempt at its run replaced it.
        if !self.calls.iter().any(|on| Some(on.id) == self.cursor) {
            self.cursor = None;
        }
    }

    fn at(&self) -> usize {
        let at = |id| self.calls.iter().position(|on| on.id == id);
        self.cursor.and_then(at).unwrap_or(0)
    }

    /// Reads what the selected call has said, if it isn't what's shown or it's
    /// `new`.
    pub fn read(&mut self, outputs: &Outputs, new: bool) {
        let Some(on) = self.calls.get(self.at()) else {
            self.heard = None;
            return;
        };
        if !new && self.heard.as_ref().is_some_and(|(id, _)| *id == on.id) {
            return;
        }
        let failed = matches!(self.heard, Some((id, None)) if id == on.id);
        let heard = match outputs.read(on.run, on.id) {
            Ok(heard) => Some(heard.unwrap_or_default()),
            Err(err) => {
                if !failed {
                    warn!(url = %on.key.url(), "not showing what a data tool said: {err:?}");
                }
                None
            }
        };
        self.heard = Some((on.id, heard));
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind != KeyEventKind::Press {
            return Outcome::Open;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Outcome::Quit;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 't') => return Outcome::Close,
            KeyCode::Enter => return Outcome::Dashboard,
            // With no calls there's no PR, and the list says so.
            KeyCode::Char('o') => {
                if let Some(on) = self.calls.get(self.at()) {
                    return Outcome::GitHub(on.key.clone());
                }
            }
            KeyCode::Char('j') | KeyCode::Down => self.move_to(self.at() + 1),
            KeyCode::Char('k') | KeyCode::Up => self.move_to(self.at().saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => self.move_to(0),
            KeyCode::Char('G') | KeyCode::End => self.move_to(usize::MAX),
            // Held to what there is as it's drawn, which knows that.
            KeyCode::PageUp | KeyCode::Char('u') => self.up = self.up.saturating_add(10),
            KeyCode::PageDown | KeyCode::Char('d') => self.up = self.up.saturating_sub(10),
            _ => {}
        }
        Outcome::Open
    }

    fn move_to(&mut self, to: usize) {
        let to = to.min(self.calls.len().saturating_sub(1));
        // At the top it goes on to the next that starts.
        let on = self.calls.get(to).filter(|_| to > 0);
        self.cursor = on.map(|on| on.id);
        self.up = 0;
    }

    pub fn render(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        frame.render_widget(Clear, area);
        let block = Block::bordered().title(" Tool outputs ");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let rows = u16::try_from(self.calls.len().clamp(1, LIST_ROWS)).unwrap_or(1);
        let [list, asked, said, hint] = Layout::vertical([
            Constraint::Length(rows),
            Constraint::Length(2),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        let hint_text = " j/k call · u/d scroll · Enter dashboard · o GitHub · Esc closes";
        frame.render_widget(Paragraph::new(hint_text.dark_gray()), hint);
        let at = self.at();
        let Some(selected) = self.calls.get(at) else {
            frame.render_widget(
                Paragraph::new(" No agent has called a data tool yet."),
                list,
            );
            return;
        };
        let first = (at + 1).saturating_sub(usize::from(list.height));
        let listed = self.calls.iter().enumerate().skip(first);
        let lines: Vec<_> = listed
            .take(usize::from(list.height))
            .map(|(i, on)| self.row(on, i == at))
            .collect();
        frame.render_widget(Paragraph::new(lines), list);
        let arguments = format!(" with {}", clean_text(&selected.call.arguments));
        frame.render_widget(Paragraph::new(arguments.dark_gray()), asked);

        let width = usize::from(said.width);
        let lines = match &self.heard {
            Some((id, Some(heard))) if *id == selected.id => spoken(heard, width),
            Some((id, None)) if *id == selected.id => {
                vec![
                    " What it said can't be read; the log says why."
                        .red()
                        .into(),
                ]
            }
            _ => Vec::new(),
        };
        let height = usize::from(said.height);
        let furthest = lines.len().saturating_sub(height);
        self.up = self.up.min(furthest);
        let shown: Vec<_> = lines
            .into_iter()
            .skip(furthest - self.up)
            .take(height)
            .collect();
        frame.render_widget(Paragraph::new(shown), said);
    }

    fn row(&self, on: &CallOnRecord, here: bool) -> Line<'static> {
        let going = self.going.iter().find(|going| going.call == on.id);
        let (words, color) = match going.map(|going| going.stage) {
            Some(Stage::Waiting) => ("waiting its turn".into(), Color::Yellow),
            Some(Stage::Running(since)) => {
                let secs = since.elapsed().as_secs();
                (format!("running {secs}s"), Color::Cyan)
            }
            None => ended(on.call.error.as_deref()),
        };
        let style = if here {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        let chat = if on.call.chat.is_some() {
            " in a chat"
        } else {
            ""
        };
        Line::from(vec![
            Span::styled(format!(" {} ", clean_text(&on.call.tool)), style.bold()),
            Span::styled(format!("{}{chat} ", on.key.url()), style),
            Span::styled(format!(" {words}"), Style::new().fg(color)),
        ])
    }
}

/// How a call that's over ended, by the code `serve` recorded.
fn ended(error: Option<&str>) -> (String, Color) {
    match error {
        None => ("done".into(), Color::Green),
        Some(error) => (clean_text(&error.replace('_', " ")), Color::Red),
    }
}

/// What a command said, in lines of `width`. Its stderr comes last, since the
/// end is what's shown and a login asks there.
fn spoken(heard: &Heard, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (name, said, cut) in [
        (
            "stdout",
            &heard.stdout,
            "it had more to say, and was stopped",
        ),
        ("stderr", &heard.stderr, "it said more before this"),
    ] {
        if said.text.is_empty() {
            continue;
        }
        let cut = if said.cut {
            format!(" · {cut}")
        } else {
            String::new()
        };
        lines.push(Line::from(format!("── {name}{cut} ──").dark_gray()));
        let text = clean_output(&said.text).replace('\t', "    ");
        lines.extend(
            text.lines()
                .flat_map(|line| wrapped(line, width))
                .map(Line::from),
        );
    }
    if lines.is_empty() {
        lines.push(" It has said nothing.".dark_gray().into());
    }
    lines
}

/// `line` in as many of `width` as it takes, with nothing added where it's
/// broken, so that an address can be copied from it.
fn wrapped(line: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut wide = 0;
    for c in line.chars() {
        let columns = Span::raw(c.to_string()).width();
        if wide + columns > width && wide > 0 {
            lines.push(String::new());
            wide = 0;
        }
        wide += columns;
        if let Some(last) = lines.last_mut() {
            last.push(c);
        }
    }
    lines
}
