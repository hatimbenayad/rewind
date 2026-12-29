use crate::diff::{format_bytes, DiffLineKind, FileDiff};
use crate::store::{Snapshot, Store};
use anyhow::{bail, Result};
use chrono::Local;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::io::{self, IsTerminal, Stdout};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivePane {
    Timeline,
    Diff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffMode {
    VsParent,
    VsWorkingTree,
}

#[derive(Debug, Clone)]
enum Modal {
    ConfirmRestore { step_id: u64 },
    CheckpointInput { input: String },
}

/// High-contrast monochrome + muted steel-blue / warm-gold palette (honors NO_COLOR).
#[derive(Debug, Clone, Copy)]
struct Theme {
    no_color: bool,
}

impl Theme {
    fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
            || std::env::var("CLICOLOR").map(|v| v == "0").unwrap_or(false);
        Self { no_color }
    }

    fn header_bg(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(Color::Indexed(235)).fg(Color::White)
        }
    }

    fn brand_badge(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
                .bg(Color::Indexed(75))
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        }
    }

    fn border(&self, active: bool) -> Style {
        if self.no_color {
            if active {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            }
        } else if active {
            Style::default().fg(Color::Indexed(75))
        } else {
            Style::default().fg(Color::Indexed(240))
        }
    }

    fn title(&self, active: bool) -> Style {
        if self.no_color {
            if active {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            }
        } else if active {
            Style::default()
                .fg(Color::Indexed(75))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        }
    }

    fn selected_row(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default().bg(Color::Indexed(237))
        }
    }

    fn step_id(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::Indexed(179))
                .add_modifier(Modifier::BOLD)
        }
    }

    fn badge(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Indexed(179))
        }
    }

    fn accent(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Indexed(75))
        }
    }

    fn muted(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(Color::Indexed(244))
        }
    }

    fn ins(&self) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(Color::Indexed(108))
        }
    }

    fn del(&self) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(Color::Indexed(174))
        }
    }

    fn hunk(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Indexed(75))
        }
    }

    fn file_header(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        }
    }

    fn status_toast(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
                .bg(Color::Indexed(236))
                .fg(Color::Indexed(179))
                .add_modifier(Modifier::BOLD)
        }
    }
}

struct RenderedDiff {
    title: String,
    lines: Vec<Line<'static>>,
}

struct App<'a> {
    store: &'a Store,
    theme: Theme,
    /// Snapshots in reverse-chronological order (newest at index 0).
    snapshots: Vec<Snapshot>,
    list_state: ListState,
    active_pane: ActivePane,
    diff_mode: DiffMode,
    diff_scroll: u16,
    cached_diff: RenderedDiff,
    store_bytes: u64,
    modal: Option<Modal>,
    status: Option<(String, Instant)>,
    should_quit: bool,
}

impl<'a> App<'a> {
    fn new(store: &'a Store) -> Result<Self> {
        let theme = Theme::detect();
        let mut app = Self {
            store,
            theme,
            snapshots: Vec::new(),
            list_state: ListState::default(),
            active_pane: ActivePane::Timeline,
            diff_mode: DiffMode::VsParent,
            diff_scroll: 0,
            cached_diff: RenderedDiff {
                title: " Diff Preview ".to_string(),
                lines: Vec::new(),
            },
            store_bytes: 0,
            modal: None,
            status: None,
            should_quit: false,
        };
        app.reload(None)?;
        Ok(app)
    }

    fn reload(&mut self, select_step_id: Option<u64>) -> Result<()> {
        let mut all = self.store.load_all_snapshots()?;
        all.reverse(); // Newest first
        self.snapshots = all;
        self.store_bytes = self.store.store_disk_usage().unwrap_or(0);

        if self.snapshots.is_empty() {
            self.list_state.select(None);
        } else if let Some(target_id) = select_step_id {
            let idx = self
                .snapshots
                .iter()
                .position(|s| s.id == target_id)
                .unwrap_or(0);
            self.list_state.select(Some(idx));
        } else {
            let curr = self.list_state.selected().unwrap_or(0);
            self.list_state
                .select(Some(curr.min(self.snapshots.len() - 1)));
        }

        self.refresh_diff();
        Ok(())
    }

    fn selected_snapshot(&self) -> Option<&Snapshot> {
        self.list_state
            .selected()
            .and_then(|idx| self.snapshots.get(idx))
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    fn refresh_diff(&mut self) {
        self.diff_scroll = 0;
        let Some(snap) = self.selected_snapshot().cloned() else {
            self.cached_diff = RenderedDiff {
                title: " Diff Preview ".to_string(),
                lines: vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "  No snapshots recorded yet.",
                        self.theme.muted(),
                    )),
                    Line::from(Span::styled(
                        "  Press 's' to capture a checkpoint, or run 'rewind run -- <cmd>'.",
                        self.theme.muted(),
                    )),
                ],
            };
            return;
        };

        let (title_prefix, diffs_res) = match self.diff_mode {
            DiffMode::VsParent => {
                let prefix = match snap.parent_id {
                    Some(pid) => format!("#{pid} -> #{}", snap.id),
                    None => format!("empty -> #{} (baseline)", snap.id),
                };
                (prefix, self.store.diff_step_vs_parent(&snap, 3))
            }
            DiffMode::VsWorkingTree => {
                let prefix = format!("#{} -> working tree", snap.id);
                (prefix, self.store.diff_step_vs_working_tree(&snap, 3))
            }
        };

        match diffs_res {
            Ok(diffs) => {
                let total_ins: usize = diffs.iter().map(|d| d.insertions).sum();
                let total_del: usize = diffs.iter().map(|d| d.deletions).sum();
                let file_count = diffs.len();
                let title = format!(
                    " Diff: {} ({} {}, +{}/-{}) ",
                    title_prefix,
                    file_count,
                    if file_count == 1 { "file" } else { "files" },
                    total_ins,
                    total_del
                );
                let lines = build_diff_lines(&diffs, self.theme, &title_prefix);
                self.cached_diff = RenderedDiff { title, lines };
            }
            Err(err) => {
                self.cached_diff = RenderedDiff {
                    title: format!(" Diff: {title_prefix} (error) "),
                    lines: vec![Line::from(Span::styled(
                        format!("  Failed to load diff: {err}"),
                        self.theme.del(),
                    ))],
                };
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // Ignore key release events on Windows terminals.
        if key.kind != KeyEventKind::Press {
            return;
        }

        // Ctrl+C always exits cleanly.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        // Route input to active modal first.
        if let Some(modal) = self.modal.clone() {
            self.handle_modal_key(modal, key);
            return;
        }

        // Clear stale status messages on next user interaction.
        if let Some((_, ts)) = self.status {
            if ts.elapsed() > Duration::from_secs(2) {
                self.status = None;
            }
        }

        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Tab | KeyCode::BackTab => {
                self.active_pane = match self.active_pane {
                    ActivePane::Timeline => ActivePane::Diff,
                    ActivePane::Diff => ActivePane::Timeline,
                };
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.active_pane = ActivePane::Timeline;
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.active_pane = ActivePane::Diff;
            }
            KeyCode::Char('d') => {
                self.diff_mode = match self.diff_mode {
                    DiffMode::VsParent => DiffMode::VsWorkingTree,
                    DiffMode::VsWorkingTree => DiffMode::VsParent,
                };
                self.refresh_diff();
            }
            KeyCode::Char('r') => {
                let current_id = self.selected_snapshot().map(|s| s.id);
                if let Err(err) = self.reload(current_id) {
                    self.set_status(format!("Refresh failed: {err}"));
                } else {
                    self.set_status("Reloaded timeline from disk");
                }
            }
            KeyCode::Char('s') => {
                self.modal = Some(Modal::CheckpointInput {
                    input: String::new(),
                });
            }
            KeyCode::Enter => {
                if let Some(snap) = self.selected_snapshot() {
                    self.modal = Some(Modal::ConfirmRestore { step_id: snap.id });
                }
            }
            KeyCode::Up | KeyCode::Char('k') => match self.active_pane {
                ActivePane::Timeline => self.move_selection(-1),
                ActivePane::Diff => self.scroll_diff(-1),
            },
            KeyCode::Down | KeyCode::Char('j') => match self.active_pane {
                ActivePane::Timeline => self.move_selection(1),
                ActivePane::Diff => self.scroll_diff(1),
            },
            KeyCode::PageUp => match self.active_pane {
                ActivePane::Timeline => self.move_selection(-10),
                ActivePane::Diff => self.scroll_diff(-15),
            },
            KeyCode::PageDown => match self.active_pane {
                ActivePane::Timeline => self.move_selection(10),
                ActivePane::Diff => self.scroll_diff(15),
            },
            KeyCode::Home | KeyCode::Char('g') => match self.active_pane {
                ActivePane::Timeline => self.select_index(0),
                ActivePane::Diff => self.diff_scroll = 0,
            },
            KeyCode::End | KeyCode::Char('G') => match self.active_pane {
                ActivePane::Timeline => {
                    if !self.snapshots.is_empty() {
                        self.select_index(self.snapshots.len() - 1);
                    }
                }
                ActivePane::Diff => {
                    let max_scroll = self.cached_diff.lines.len().saturating_sub(1);
                    self.diff_scroll = max_scroll.min(u16::MAX as usize) as u16;
                }
            },
            _ => {}
        }
    }

    fn handle_modal_key(&mut self, modal: Modal, key: KeyEvent) {
        match modal {
            Modal::ConfirmRestore { step_id } => match key.code {
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.modal = None;
                    match self.store.restore(step_id, None) {
                        Ok(report) => {
                            let _ = self.reload(Some(step_id));
                            self.set_status(format!(
                                "Restored working tree to #{} ({} written, {} deleted; safety backup #{})",
                                report.target_id,
                                report.files_written,
                                report.files_deleted,
                                report.safety_snapshot_id
                            ));
                        }
                        Err(err) => {
                            self.set_status(format!("Restore failed: {err}"));
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') => {
                    self.modal = None;
                    self.set_status("Restore cancelled");
                }
                _ => {}
            },
            Modal::CheckpointInput { mut input } => match key.code {
                KeyCode::Esc => {
                    self.modal = None;
                }
                KeyCode::Enter => {
                    self.modal = None;
                    let trimmed = input.trim();
                    let label = if trimmed.is_empty() {
                        Some("checkpoint".to_string())
                    } else {
                        Some(trimmed.to_string())
                    };
                    match self.store.capture_snapshot(label, true) {
                        Ok(Some(snap)) => {
                            let _ = self.reload(Some(snap.id));
                            self.set_status(format!(
                                "Saved checkpoint #{} ({})",
                                snap.id,
                                snap.label.as_deref().unwrap_or("checkpoint")
                            ));
                        }
                        Ok(None) => self.set_status("No checkpoint written"),
                        Err(err) => self.set_status(format!("Checkpoint failed: {err}")),
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                    self.modal = Some(Modal::CheckpointInput { input });
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    if input.len() < 64 {
                        input.push(c);
                    }
                    self.modal = Some(Modal::CheckpointInput { input });
                }
                _ => {}
            },
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.snapshots.is_empty() {
            return;
        }
        let len = self.snapshots.len() as isize;
        let current = self.list_state.selected().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, len - 1) as usize;
        self.select_index(next);
    }

    fn select_index(&mut self, idx: usize) {
        if self.snapshots.is_empty() {
            return;
        }
        let bounded = idx.min(self.snapshots.len() - 1);
        if self.list_state.selected() != Some(bounded) {
            self.list_state.select(Some(bounded));
            self.refresh_diff();
        }
    }

    fn scroll_diff(&mut self, delta: isize) {
        let max_scroll = self.cached_diff.lines.len().saturating_sub(1) as isize;
        let current = self.diff_scroll as isize;
        let next = (current + delta).clamp(0, max_scroll);
        self.diff_scroll = next.min(u16::MAX as isize) as u16;
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(5),
                Constraint::Length(1),
            ])
            .split(area);

        self.draw_header(frame, outer[0]);

        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
            .split(outer[1]);

        self.draw_timeline(frame, body[0]);
        self.draw_diff(frame, body[1]);
        self.draw_footer(frame, outer[2]);

        if let Some(modal) = self.modal.clone() {
            self.draw_modal(frame, area, &modal);
        }
    }

    fn draw_header(&self, frame: &mut Frame, area: Rect) {
        let git = self.store.repo().git_metadata();
        let git_info = match (git.branch, git.head) {
            (Some(b), Some(h)) => format!("  {b} @ {}", &h[..h.len().min(7)]),
            (Some(b), None) => format!("  {b}"),
            (None, Some(h)) => format!("  detached @ {}", &h[..h.len().min(7)]),
            (None, None) => "  (no git)".to_string(),
        };

        let mode_label = match self.diff_mode {
            DiffMode::VsParent => "Diff: vs parent",
            DiffMode::VsWorkingTree => "Diff: vs working tree",
        };

        let left_spans = vec![
            Span::styled(" REWIND ", self.theme.brand_badge()),
            Span::styled(
                format!(" {} ", self.store.repo().display_name()),
                self.theme.header_bg().add_modifier(Modifier::BOLD),
            ),
            Span::styled(git_info, self.theme.muted()),
            Span::styled(
                format!(
                    "   {} {} ({})   ",
                    self.snapshots.len(),
                    if self.snapshots.len() == 1 {
                        "step"
                    } else {
                        "steps"
                    },
                    format_bytes(self.store_bytes)
                ),
                self.theme.muted(),
            ),
            Span::styled(format!("[{mode_label}]"), self.theme.accent()),
        ];

        let header = Paragraph::new(Line::from(left_spans)).style(self.theme.header_bg());
        frame.render_widget(header, area);
    }

    fn draw_timeline(&mut self, frame: &mut Frame, area: Rect) {
        let active = self.active_pane == ActivePane::Timeline;
        let block = Block::default()
            .title(Span::styled(" Timeline ", self.theme.title(active)))
            .borders(Borders::ALL)
            .border_style(self.theme.border(active));

        if self.snapshots.is_empty() {
            let empty = Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled("  Timeline is empty.", self.theme.muted())),
                Line::from(Span::styled(
                    "  Press 's' to save a snapshot.",
                    self.theme.muted(),
                )),
            ])
            .block(block);
            frame.render_widget(empty, area);
            return;
        }

        let inner_width = area.width.saturating_sub(4) as usize;
        let selected_idx = self.list_state.selected();

        let items: Vec<ListItem> = self
            .snapshots
            .iter()
            .enumerate()
            .map(|(i, snap)| {
                let is_selected = selected_idx == Some(i);
                let marker = if is_selected { "▸ " } else { "  " };
                let local_time = snap
                    .timestamp
                    .with_timezone(&Local)
                    .format("%H:%M:%S")
                    .to_string();

                let mut top_spans = vec![
                    Span::styled(marker, self.theme.accent()),
                    Span::styled(format!("#{:<4}", snap.id), self.theme.step_id()),
                    Span::styled(format!(" {local_time}"), self.theme.muted()),
                ];
                if let Some(label) = &snap.label {
                    top_spans.push(Span::raw(" "));
                    top_spans.push(Span::styled(format!("[{label}]"), self.theme.badge()));
                }

                let file_count = snap.changes.len();
                let ins = snap.total_insertions();
                let del = snap.total_deletions();
                let prefix_text = format!("    {}f +{}/-{} ", file_count, ins, del);
                let avail = inner_width.saturating_sub(prefix_text.len()).max(8);
                let summary = truncate_str(&snap.short_files_summary(2), avail);

                let bottom_line = Line::from(vec![
                    Span::styled(format!("    {file_count}f "), self.theme.muted()),
                    Span::styled(format!("+{ins}"), self.theme.ins()),
                    Span::styled("/", self.theme.muted()),
                    Span::styled(format!("-{del} "), self.theme.del()),
                    Span::styled(summary, self.theme.muted()),
                ]);

                ListItem::new(vec![Line::from(top_spans), bottom_line])
            })
            .collect();

        let list = List::new(items)
            .block(block)
            .highlight_style(self.theme.selected_row());
        frame.render_stateful_widget(list, area, &mut self.list_state);
    }

    fn draw_diff(&self, frame: &mut Frame, area: Rect) {
        let active = self.active_pane == ActivePane::Diff;
        let total_lines = self.cached_diff.lines.len();
        let scroll_badge = if total_lines > 0 {
            format!(" {}/{} ", self.diff_scroll as usize + 1, total_lines)
        } else {
            String::new()
        };

        let block = Block::default()
            .title(Span::styled(
                self.cached_diff.title.as_str(),
                self.theme.title(active),
            ))
            .title_bottom(
                Line::from(Span::styled(scroll_badge, self.theme.muted()))
                    .alignment(Alignment::Right),
            )
            .borders(Borders::ALL)
            .border_style(self.theme.border(active));

        let paragraph = Paragraph::new(self.cached_diff.lines.clone())
            .block(block)
            .scroll((self.diff_scroll, 0));
        frame.render_widget(paragraph, area);
    }

    fn draw_footer(&self, frame: &mut Frame, area: Rect) {
        if let Some((msg, _)) = &self.status {
            let toast = Paragraph::new(Line::from(Span::styled(
                format!(" {msg} "),
                self.theme.status_toast(),
            )));
            frame.render_widget(toast, area);
            return;
        }

        let keys = Line::from(vec![
            Span::styled(" ↑/↓ ", self.theme.accent()),
            Span::styled("scrub  ", self.theme.muted()),
            Span::styled("Tab ", self.theme.accent()),
            Span::styled("pane  ", self.theme.muted()),
            Span::styled("d ", self.theme.accent()),
            Span::styled("diff mode  ", self.theme.muted()),
            Span::styled("Enter ", self.theme.accent()),
            Span::styled("restore  ", self.theme.muted()),
            Span::styled("s ", self.theme.accent()),
            Span::styled("checkpoint  ", self.theme.muted()),
            Span::styled("r ", self.theme.accent()),
            Span::styled("refresh  ", self.theme.muted()),
            Span::styled("q ", self.theme.accent()),
            Span::styled("quit", self.theme.muted()),
        ]);
        frame.render_widget(Paragraph::new(keys), area);
    }

    fn draw_modal(&self, frame: &mut Frame, area: Rect, modal: &Modal) {
        match modal {
            Modal::ConfirmRestore { step_id } => {
                let popup = centered_rect(58, 9, area);
                frame.render_widget(Clear, popup);

                let snap_info = self
                    .snapshots
                    .iter()
                    .find(|s| s.id == *step_id)
                    .map(|s| {
                        let ts = s
                            .timestamp
                            .with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M:%S");
                        let lbl = s
                            .label
                            .as_deref()
                            .map(|l| format!(" [{l}]"))
                            .unwrap_or_default();
                        format!("Step #{step_id} · {ts}{lbl} ({} files)", s.tree.len())
                    })
                    .unwrap_or_else(|| format!("Step #{step_id}"));

                let block = Block::default()
                    .title(Span::styled(" Confirm Restore ", self.theme.badge()))
                    .borders(Borders::ALL)
                    .border_style(self.theme.border(true));

                let body = Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        format!("  Restore working tree to step #{step_id}?"),
                        self.theme.file_header(),
                    )),
                    Line::from(Span::styled(format!("  {snap_info}"), self.theme.muted())),
                    Line::from(""),
                    Line::from(Span::styled(
                        "  A 'pre-rewind' safety snapshot will be saved first.",
                        self.theme.accent(),
                    )),
                    Line::from(""),
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled("[Enter / y]", self.theme.step_id()),
                        Span::styled(" Restore    ", self.theme.muted()),
                        Span::styled("[Esc / n]", self.theme.accent()),
                        Span::styled(" Cancel", self.theme.muted()),
                    ]),
                ])
                .block(block)
                .wrap(Wrap { trim: false });

                frame.render_widget(body, popup);
            }
            Modal::CheckpointInput { input } => {
                let popup = centered_rect(56, 8, area);
                frame.render_widget(Clear, popup);

                let block = Block::default()
                    .title(Span::styled(" Manual Checkpoint ", self.theme.badge()))
                    .borders(Borders::ALL)
                    .border_style(self.theme.border(true));

                let body = Paragraph::new(vec![
                    Line::from(""),
                    Line::from(Span::styled(
                        "  Optional checkpoint label:",
                        self.theme.muted(),
                    )),
                    Line::from(vec![
                        Span::styled("  > ", self.theme.accent()),
                        Span::styled(input.as_str(), self.theme.file_header()),
                        Span::styled("█", self.theme.step_id()),
                    ]),
                    Line::from(""),
                    Line::from(vec![
                        Span::raw("  "),
                        Span::styled("[Enter]", self.theme.step_id()),
                        Span::styled(" Save    ", self.theme.muted()),
                        Span::styled("[Esc]", self.theme.accent()),
                        Span::styled(" Cancel", self.theme.muted()),
                    ]),
                ])
                .block(block);

                frame.render_widget(body, popup);
            }
        }
    }
}

fn build_diff_lines(diffs: &[FileDiff], theme: Theme, context_label: &str) -> Vec<Line<'static>> {
    if diffs.is_empty() {
        return vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("  No file differences ({context_label})."),
                theme.muted(),
            )),
        ];
    }

    let mut out = Vec::new();
    for (idx, fd) in diffs.iter().enumerate() {
        if idx > 0 {
            out.push(Line::from(""));
        }

        // File banner
        let mut header_spans = vec![
            Span::styled("─── ", theme.muted()),
            Span::styled(fd.path.clone(), theme.file_header()),
            Span::styled(" ", theme.muted()),
        ];
        if !fd.is_binary {
            header_spans.push(Span::styled(format!("+{}", fd.insertions), theme.ins()));
            header_spans.push(Span::styled("/", theme.muted()));
            header_spans.push(Span::styled(format!("-{}", fd.deletions), theme.del()));
        } else {
            header_spans.push(Span::styled("[binary]", theme.badge()));
        }
        out.push(Line::from(header_spans));

        for dl in &fd.lines {
            match dl.kind {
                DiffLineKind::FileHeader => {
                    // Already rendered a crisp file banner; keep compact diff markers dim.
                    out.push(Line::from(Span::styled(
                        format!("  {}", dl.content),
                        theme.muted(),
                    )));
                }
                DiffLineKind::HunkHeader => {
                    out.push(Line::from(Span::styled(
                        format!("  {}", dl.content),
                        theme.hunk(),
                    )));
                }
                DiffLineKind::Meta => {
                    out.push(Line::from(Span::styled(
                        format!("  {}", dl.content),
                        theme.badge(),
                    )));
                }
                DiffLineKind::Context => {
                    let gutter = format_gutter(dl.old_lineno, dl.new_lineno);
                    out.push(Line::from(vec![
                        Span::styled(gutter, theme.muted()),
                        Span::raw(format!("  {}", dl.content)),
                    ]));
                }
                DiffLineKind::Insert => {
                    let gutter = format_gutter(dl.old_lineno, dl.new_lineno);
                    out.push(Line::from(vec![
                        Span::styled(gutter, theme.muted()),
                        Span::styled(format!("+ {}", dl.content), theme.ins()),
                    ]));
                }
                DiffLineKind::Delete => {
                    let gutter = format_gutter(dl.old_lineno, dl.new_lineno);
                    out.push(Line::from(vec![
                        Span::styled(gutter, theme.muted()),
                        Span::styled(format!("- {}", dl.content), theme.del()),
                    ]));
                }
            }
        }
    }
    out
}

fn format_gutter(old_no: Option<usize>, new_no: Option<usize>) -> String {
    let o = old_no
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".to_string());
    let n = new_no
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".to_string());
    format!("{o} {n} │ ")
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else if max_chars <= 1 {
        "…".to_string()
    } else {
        let truncated: String = s.chars().take(max_chars - 1).collect();
        format!("{truncated}…")
    }
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let w = width.min(area.width.saturating_sub(2));
    let h = height.min(area.height.saturating_sub(2));
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

/// Launch the interactive `ratatui` TUI timeline scrubber.
pub fn run_tui(store: &Store) -> Result<()> {
    if !io::stdout().is_terminal() {
        bail!("stdout is not an interactive terminal; use 'rewind log' for non-interactive output");
    }

    // Ensure panics restore the terminal before printing backtraces.
    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original_hook(info);
    }));

    let mut guard = TerminalGuard::enter()?;
    let mut app = App::new(store)?;

    while !app.should_quit {
        guard.terminal.draw(|f| app.draw(f))?;

        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(key) = event::read()? {
                app.handle_key(key);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::RepoContext;
    use ratatui::backend::TestBackend;
    use std::fs;
    use tempfile::TempDir;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn tui_scrubs_toggles_diff_checkpoints_and_restores() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("app.rs"),
            "fn main() { println!(\"v0\"); }\n",
        )
        .unwrap();

        let repo = RepoContext::discover(Some(dir.path())).unwrap();
        let store = Store::new(repo);
        store
            .capture_snapshot(Some("baseline".into()), true)
            .unwrap();

        fs::write(
            dir.path().join("app.rs"),
            "fn main() { println!(\"v1\"); }\n",
        )
        .unwrap();
        store.capture_snapshot(None, false).unwrap();

        let mut app = App::new(&store).unwrap();
        assert_eq!(app.snapshots.len(), 2);
        assert_eq!(app.selected_snapshot().unwrap().id, 1);

        // Render initial frame on a headless TestBackend
        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();

        // Toggle diff mode (`d`) and switch pane (`Tab`)
        app.handle_key(press(KeyCode::Char('d')));
        assert_eq!(app.diff_mode, DiffMode::VsWorkingTree);
        app.handle_key(press(KeyCode::Tab));
        assert_eq!(app.active_pane, ActivePane::Diff);
        app.handle_key(press(KeyCode::Tab));
        assert_eq!(app.active_pane, ActivePane::Timeline);

        // Save manual named checkpoint (`s` -> type label -> Enter)
        app.handle_key(press(KeyCode::Char('s')));
        assert!(matches!(app.modal, Some(Modal::CheckpointInput { .. })));
        for ch in "before-fix".chars() {
            app.handle_key(press(KeyCode::Char(ch)));
        }
        terminal.draw(|f| app.draw(f)).unwrap();
        app.handle_key(press(KeyCode::Enter));
        assert!(app.modal.is_none());
        assert_eq!(app.snapshots.len(), 3);
        assert_eq!(
            app.selected_snapshot().unwrap().label.as_deref(),
            Some("before-fix")
        );

        // Scrub down to baseline #0 and restore via modal (`Enter` -> `y`)
        app.handle_key(press(KeyCode::Char('G')));
        assert_eq!(app.selected_snapshot().unwrap().id, 0);
        app.handle_key(press(KeyCode::Enter));
        assert!(matches!(
            app.modal,
            Some(Modal::ConfirmRestore { step_id: 0 })
        ));
        terminal.draw(|f| app.draw(f)).unwrap();
        app.handle_key(press(KeyCode::Char('y')));
        assert!(app.modal.is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join("app.rs")).unwrap(),
            "fn main() { println!(\"v0\"); }\n"
        );
        // Safety snapshot #3 was automatically created
        assert_eq!(app.snapshots.len(), 4);
        assert_eq!(app.snapshots[0].label.as_deref(), Some("pre-rewind"));
    }
}
