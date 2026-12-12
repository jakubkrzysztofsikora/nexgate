use crate::app::{AppState, EventLevel};
use crate::config::{Model, Protocol, Provider, RouterStrategy};
use anyhow::{Context, Result};
use crossterm::event::{self, Event as TermEvent, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Cell, Gauge, List, ListItem, Paragraph, Row, Table, Tabs};
use ratatui::{Frame, Terminal};
use std::io::{self, IsTerminal};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const VOID: Color = Color::Rgb(0x0b, 0x0b, 0x0e);
const PAPER: Color = Color::Rgb(0xf4, 0xef, 0xe2);
const MINION: Color = Color::Rgb(0xfd, 0xd0, 0x49);
const SLIME: Color = Color::Rgb(0x02, 0xd8, 0x96);
const SKY: Color = Color::Rgb(0x70, 0xa8, 0xff);
const RED: Color = Color::Rgb(0xfd, 0x51, 0x69);
const MUTED: Color = Color::Rgb(0xa4, 0xa3, 0xad);

#[derive(Clone, Copy)]
enum View {
    Overview,
    Models,
    Routes,
    Cache,
    Settings,
    Events,
    Help,
}

impl View {
    const ALL: [Self; 7] = [
        Self::Overview,
        Self::Models,
        Self::Routes,
        Self::Cache,
        Self::Settings,
        Self::Events,
        Self::Help,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Overview => "SIGNAL",
            Self::Models => "MODELS",
            Self::Routes => "ROUTERS",
            Self::Cache => "CACHE",
            Self::Settings => "SETTINGS",
            Self::Events => "EVENTS",
            Self::Help => "HELP",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Models => 1,
            Self::Routes => 2,
            Self::Cache => 3,
            Self::Settings => 4,
            Self::Events => 5,
            Self::Help => 6,
        }
    }
}

pub struct Tui {
    state: Arc<AppState>,
    view: View,
    selected: usize,
    input: Option<String>,
    status: String,
    quit: bool,
    signal: Arc<AtomicBool>,
}

impl Tui {
    pub fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            view: View::Overview,
            selected: 0,
            input: None,
            status: "READY // local config, no prompt logs".into(),
            quit: false,
            signal: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_signal(mut self, signal: Arc<AtomicBool>) -> Self {
        self.signal = signal;
        self
    }

    pub fn run(mut self) -> Result<()> {
        if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
            anyhow::bail!("TUI needs a terminal; use 'nexgate serve' for headless mode");
        }
        enable_raw_mode().context("cannot enable raw terminal mode")?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen).context("cannot enter alternate screen")?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend).context("cannot initialize terminal")?;
        let result = self.event_loop(&mut terminal);
        disable_raw_mode().ok();
        execute!(terminal.backend_mut(), LeaveAlternateScreen).ok();
        terminal.show_cursor().ok();
        result
    }

    fn event_loop(&mut self, terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> Result<()> {
        while !self.quit && !self.signal.load(Ordering::Relaxed) {
            terminal.draw(|frame| self.draw(frame))?;
            if event::poll(Duration::from_millis(120))? {
                if let TermEvent::Key(key) = event::read()? {
                    if key.kind == event::KeyEventKind::Press {
                        self.handle_key(key.code, key.modifiers)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Result<()> {
        if let Some(input) = &mut self.input {
            match code {
                KeyCode::Esc => self.input = None,
                KeyCode::Enter => {
                    let command = self.input.take().unwrap_or_default();
                    let result = execute_command(&self.state, &command);
                    self.status = match result {
                        Ok(message) => message,
                        Err(error) => format!("ERROR // {error}"),
                    };
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char(c) if !c.is_control() => input.push(c),
                _ => {}
            }
            return Ok(());
        }
        match code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => self.quit = true,
            KeyCode::Tab | KeyCode::Right => {
                self.view = View::ALL[(self.view.index() + 1) % View::ALL.len()];
                self.selected = 0;
            }
            KeyCode::BackTab | KeyCode::Left => {
                self.view = View::ALL[(self.view.index() + View::ALL.len() - 1) % View::ALL.len()];
                self.selected = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => self.selected = self.selected.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Char(c @ '1'..='7') => {
                let index = c.to_digit(10).unwrap_or(1) as usize - 1;
                self.view = View::ALL[index];
                self.selected = 0;
            }
            KeyCode::Char('?') => self.view = View::Help,
            KeyCode::Char(':') => self.input = Some(String::new()),
            KeyCode::Char('c') => {
                self.state.cache.clear();
                self.status = "CACHE // cleared".into();
            }
            KeyCode::Char('s') => self.status = save_status(&self.state),
            KeyCode::Char('r') => self.status = reload_status(&self.state),
            KeyCode::Enter => self.status = toggle_selected(&self.state, self.view, self.selected),
            KeyCode::Char('p') => self.status = cycle_strategy(&self.state, self.selected),
            _ => {}
        }
        Ok(())
    }

    fn draw(&self, frame: &mut Frame<'_>) {
        frame.render_widget(
            Block::default().style(Style::default().bg(VOID)),
            frame.area(),
        );
        let rows = Layout::vertical([
            Constraint::Length(4),
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(3),
        ])
        .split(frame.area());
        self.draw_header(frame, rows[0]);
        self.draw_nav(frame, rows[1]);
        match self.view {
            View::Overview => self.draw_overview(frame, rows[2]),
            View::Models => self.draw_models(frame, rows[2]),
            View::Routes => self.draw_routes(frame, rows[2]),
            View::Cache => self.draw_cache(frame, rows[2]),
            View::Settings => self.draw_settings(frame, rows[2]),
            View::Events => self.draw_events(frame, rows[2]),
            View::Help => self.draw_help(frame, rows[2]),
        }
        self.draw_footer(frame, rows[3]);
    }

    fn draw_header(&self, frame: &mut Frame<'_>, area: Rect) {
        let address = self
            .state
            .config_snapshot()
            .listen_addrs()
            .map(|values| {
                values
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_else(|_| "invalid-address".into());
        let title = Line::from(vec![
            Span::styled(
                " NEX",
                Style::default()
                    .fg(VOID)
                    .bg(MINION)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "GATE ",
                Style::default().fg(MINION).add_modifier(Modifier::BOLD),
            ),
            Span::styled("░▒▓ ", Style::default().fg(SLIME)),
            Span::styled(
                "LOCAL AI GATEWAY",
                Style::default().fg(PAPER).add_modifier(Modifier::BOLD),
            ),
        ]);
        let text = Text::from(vec![
            title,
            Line::from(vec![
                badge("LOOPBACK-FIRST", SLIME),
                Span::raw("  "),
                badge("RAM CACHE", SKY),
                Span::raw("  "),
                Span::styled(address, Style::default().fg(MUTED)),
            ]),
        ]);
        frame.render_widget(
            Paragraph::new(text).block(panel(" A/ CONTROL PLANE ", SKY)),
            area,
        );
    }

    fn draw_nav(&self, frame: &mut Frame<'_>, area: Rect) {
        let tabs = Tabs::new(View::ALL.iter().map(|view| view.title()))
            .select(self.view.index())
            .style(Style::default().fg(MUTED).bg(VOID))
            .highlight_style(
                Style::default()
                    .fg(VOID)
                    .bg(MINION)
                    .add_modifier(Modifier::BOLD),
            )
            .divider(" │ ")
            .block(panel(" ARC-NAV ", MINION));
        frame.render_widget(tabs, area);
    }

    fn draw_overview(&self, frame: &mut Frame<'_>, area: Rect) {
        let chunks = Layout::vertical([Constraint::Length(7), Constraint::Min(4)]).split(area);
        let cards = Layout::horizontal([Constraint::Ratio(1, 3); 3]).split(chunks[0]);
        let metrics = self.state.metrics.snapshot();
        let cache = self.state.cache.stats();
        stat_card(
            frame,
            cards[0],
            "01 / REQUESTS",
            metrics.requests,
            "success",
            metrics.successes,
            SLIME,
        );
        stat_card(
            frame,
            cards[1],
            "02 / FALLBACKS",
            metrics.fallbacks,
            "upstream errors",
            metrics.upstream_errors,
            MINION,
        );
        stat_card(
            frame,
            cards[2],
            "03 / CACHE HITS",
            cache.hits,
            "misses",
            cache.misses,
            SKY,
        );
        let events = self.state.event_snapshot();
        let items: Vec<ListItem> = events
            .iter()
            .rev()
            .take(12)
            .map(|event| {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:>6}s ", event.elapsed.as_secs()),
                        Style::default().fg(MUTED),
                    ),
                    event_marker(event.level),
                    Span::raw(format!(" {}", event.text)),
                ]))
            })
            .collect();
        frame.render_widget(
            List::new(items).block(panel(
                " LIVE SIGNAL // prompts and credentials are never logged ",
                SLIME,
            )),
            chunks[1],
        );
    }

    fn draw_models(&self, frame: &mut Frame<'_>, area: Rect) {
        let config = self.state.config_snapshot();
        let rows: Vec<Row> = config
            .models
            .iter()
            .enumerate()
            .map(|(index, (alias, model))| {
                let style = if index == self.selected {
                    Style::default().bg(SKY).fg(VOID)
                } else if model.enabled {
                    Style::default().fg(PAPER)
                } else {
                    Style::default().fg(MUTED)
                };
                Row::new(vec![
                    Cell::from(if model.enabled { "●" } else { "○" }),
                    Cell::from(alias.clone()),
                    Cell::from(model.protocol.as_str()),
                    Cell::from(model.strategy.as_str()),
                    Cell::from(model.targets.len().to_string()),
                    Cell::from(if model.cache { "exact" } else { "off" }),
                ])
                .style(style)
            })
            .collect();
        let table = Table::new(
            rows,
            [
                Constraint::Length(3),
                Constraint::Min(20),
                Constraint::Length(12),
                Constraint::Length(16),
                Constraint::Length(8),
                Constraint::Length(10),
            ],
        )
        .header(
            Row::new(["", "ALIAS", "PROTOCOL", "STRATEGY", "TARGETS", "CACHE"])
                .style(Style::default().fg(VOID).bg(MINION)),
        )
        .block(panel(
            " ARC-TABLE // Enter toggle · P strategy · : model add ",
            SKY,
        ));
        frame.render_widget(table, area);
    }

    fn draw_routes(&self, frame: &mut Frame<'_>, area: Rect) {
        let config = self.state.config_snapshot();
        let mut rows = Vec::new();
        for (alias, model) in &config.models {
            for (priority, raw) in model.targets.iter().enumerate() {
                let latency = self
                    .state
                    .router
                    .latency_ms(raw)
                    .map(|value| format!("{value:.1} ms"))
                    .unwrap_or_else(|| "learning".into());
                rows.push(Row::new(vec![
                    Cell::from(alias.clone()),
                    Cell::from((priority + 1).to_string()),
                    Cell::from(raw.clone()),
                    Cell::from(model.strategy.as_str()),
                    Cell::from(latency),
                ]));
            }
        }
        let table = Table::new(
            rows,
            [
                Constraint::Min(18),
                Constraint::Length(5),
                Constraint::Min(34),
                Constraint::Length(16),
                Constraint::Length(14),
            ],
        )
        .header(
            Row::new(["MODEL", "#", "TARGET", "POLICY", "EWMA"])
                .style(Style::default().fg(VOID).bg(SLIME)),
        )
        .block(panel(
            format!(
                " SMART ROUTERS // {} cooling ",
                self.state.router.cooldowns()
            ),
            SLIME,
        ));
        frame.render_widget(table, area);
    }

    fn draw_cache(&self, frame: &mut Frame<'_>, area: Rect) {
        let stats = self.state.cache.stats();
        let ratio = if stats.max_bytes == 0 {
            0.0
        } else {
            stats.bytes as f64 / stats.max_bytes as f64
        };
        let chunks = Layout::vertical([Constraint::Length(5), Constraint::Min(5)]).split(area);
        frame.render_widget(
            Gauge::default()
                .block(panel(" ARC-PROGRESS // exact RAM cache ", SKY))
                .gauge_style(Style::default().bg(VOID).fg(SLIME))
                .ratio(ratio.clamp(0.0, 1.0))
                .label(format!("{} / {} bytes", stats.bytes, stats.max_bytes)),
            chunks[0],
        );
        let config = self.state.config_snapshot();
        let lines = vec![
            Line::from(format!("entries       {}", stats.entries)),
            Line::from(format!("hits/misses   {}/{}", stats.hits, stats.misses)),
            Line::from(format!("TTL           {} s", config.cache.ttl_secs)),
            Line::from(format!(
                "entry limit   {} bytes",
                config.cache.max_entry_bytes
            )),
            Line::from(""),
            Line::from(vec![
                badge("NO DISK", SLIME),
                Span::raw("  "),
                badge("NO STREAMS", MINION),
            ]),
            Line::from(""),
            Line::from("C clear · : cache clear · : cache on/off"),
        ];
        frame.render_widget(
            Paragraph::new(lines).block(panel(" CACHE POLICY ", MINION)),
            chunks[1],
        );
    }

    fn draw_settings(&self, frame: &mut Frame<'_>, area: Rect) {
        let config = self.state.config_snapshot();
        let rows = vec![
            setting_row(
                "listen",
                config
                    .listen_addrs()
                    .map(|values| {
                        values
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_else(|_| "invalid-address".into()),
            ),
            setting_row(
                "gateway token",
                format!("env:{} · value hidden", config.server.token_env),
            ),
            setting_row(
                "request body",
                format!("{} bytes", config.server.max_body_bytes),
            ),
            setting_row(
                "response body",
                format!("{} bytes", config.server.max_response_bytes),
            ),
            setting_row(
                "request timeout",
                format!("{} s", config.server.request_timeout_secs),
            ),
            setting_row(
                "stream timeout",
                format!("{} s", config.server.stream_timeout_secs),
            ),
            setting_row(
                "concurrency",
                config.server.max_concurrent_requests.to_string(),
            ),
            setting_row("redirects", "disabled"),
            setting_row("remote plain HTTP", "rejected"),
            setting_row("provider keys", "environment only"),
            setting_row("config path", self.state.config_path.display().to_string()),
        ];
        let table = Table::new(rows, [Constraint::Length(24), Constraint::Min(40)])
            .header(Row::new(["SETTING", "VALUE"]).style(Style::default().fg(VOID).bg(MINION)))
            .block(panel(
                " SETTINGS // S save · R reload · restart applies server/cache limits ",
                MINION,
            ));
        frame.render_widget(table, area);
    }

    fn draw_events(&self, frame: &mut Frame<'_>, area: Rect) {
        let items: Vec<ListItem> = self
            .state
            .event_snapshot()
            .iter()
            .rev()
            .map(|event| {
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!("{:>8} ", event.elapsed.as_secs()),
                        Style::default().fg(MUTED),
                    ),
                    event_marker(event.level),
                    Span::raw(format!(" {}", event.text)),
                ]))
            })
            .collect();
        frame.render_widget(
            List::new(items).block(panel(" EVENT RING // last 200 operational events ", RED)),
            area,
        );
    }

    fn draw_help(&self, frame: &mut Frame<'_>, area: Rect) {
        let lines = vec![
            Line::from(vec![
                badge("KEYS", MINION),
                Span::raw("  Tab/←→ views · J/K select · Enter toggle · P strategy"),
            ]),
            Line::from("C clear cache · S save · R reload · : command · Q quit"),
            Line::from(""),
            Line::from(vec![badge("COMMANDS", SLIME)]),
            Line::from("provider add NAME openai|anthropic BASE_URL ENV_KEY"),
            Line::from("provider remove NAME"),
            Line::from(
                "model add ALIAS openai|anthropic priority|round_robin|least_latency TARGET...",
            ),
            Line::from("model remove ALIAS · enable ALIAS · disable ALIAS"),
            Line::from("route add ALIAS PROVIDER/MODEL · route remove ALIAS PROVIDER/MODEL"),
            Line::from("strategy ALIAS priority|round_robin|least_latency"),
            Line::from("cache clear · cache on · cache off · save · reload"),
            Line::from(""),
            Line::from("Example: provider add ollama openai http://127.0.0.1:11434/v1 OLLAMA_KEY"),
            Line::from("         model add local openai priority ollama/qwen3"),
        ];
        frame.render_widget(
            Paragraph::new(lines).block(panel(" FIELD MANUAL // no shell execution ", SKY)),
            area,
        );
    }

    fn draw_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let content = if let Some(input) = &self.input {
            Line::from(vec![
                Span::styled(":", Style::default().fg(MINION)),
                Span::raw(input),
                Span::styled("█", Style::default().fg(SLIME)),
            ])
        } else {
            Line::from(vec![
                Span::styled(
                    " ? HELP  : COMMAND  Q QUIT ",
                    Style::default().fg(VOID).bg(MINION),
                ),
                Span::raw("  "),
                Span::styled(&self.status, Style::default().fg(PAPER)),
            ])
        };
        frame.render_widget(
            Paragraph::new(content)
                .alignment(Alignment::Left)
                .block(panel(" STATUS ", SLIME)),
            area,
        );
    }
}

fn panel(title: impl Into<Line<'static>>, color: Color) -> Block<'static> {
    Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(VOID).fg(PAPER))
}

fn badge(text: &'static str, color: Color) -> Span<'static> {
    Span::styled(
        format!(" {text} "),
        Style::default()
            .fg(VOID)
            .bg(color)
            .add_modifier(Modifier::BOLD),
    )
}

fn stat_card(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    value: u64,
    label: &str,
    secondary: u64,
    color: Color,
) {
    let text = vec![
        Line::from(Span::styled(
            value.to_string(),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        Line::from(format!("{label} {secondary}")),
    ];
    frame.render_widget(
        Paragraph::new(text).block(panel(format!(" {title} "), color)),
        area,
    );
}

fn event_marker(level: EventLevel) -> Span<'static> {
    match level {
        EventLevel::Info => Span::styled("[i]", Style::default().fg(SKY)),
        EventLevel::Success => Span::styled("[+]", Style::default().fg(SLIME)),
        EventLevel::Warn => Span::styled("[!]", Style::default().fg(MINION)),
        EventLevel::Error => Span::styled("[x]", Style::default().fg(RED)),
    }
}

fn setting_row(name: &str, value: impl Into<String>) -> Row<'static> {
    Row::new(vec![Cell::from(name.to_owned()), Cell::from(value.into())])
}

fn save_status(state: &Arc<AppState>) -> String {
    let config = state.config_snapshot();
    match config.save(&state.config_path) {
        Ok(()) => format!("SAVED // {}", state.config_path.display()),
        Err(error) => format!("SAVE ERROR // {error}"),
    }
}

fn reload_status(state: &Arc<AppState>) -> String {
    match crate::config::Config::load(&state.config_path) {
        Ok(config) => match state.config.write() {
            Ok(mut current) => {
                *current = config;
                "RELOADED // routes live; server/cache limits apply after restart".into()
            }
            Err(_) => "RELOAD ERROR // config lock poisoned".into(),
        },
        Err(error) => format!("RELOAD ERROR // {error}"),
    }
}

fn toggle_selected(state: &Arc<AppState>, view: View, selected: usize) -> String {
    if !matches!(view, View::Models) {
        return "ENTER // select a model in MODELS view".into();
    }
    let alias = state.config_snapshot().models.keys().nth(selected).cloned();
    let Some(alias) = alias else {
        return "NO MODEL // use : model add".into();
    };
    match mutate_config(state, |config| {
        let model = config.models.get_mut(&alias).context("model disappeared")?;
        model.enabled = !model.enabled;
        Ok(())
    }) {
        Ok(()) => format!("TOGGLED // {alias}"),
        Err(error) => format!("TOGGLE ERROR // {error}"),
    }
}

fn cycle_strategy(state: &Arc<AppState>, selected: usize) -> String {
    let alias = state.config_snapshot().models.keys().nth(selected).cloned();
    let Some(alias) = alias else {
        return "NO MODEL // use : model add".into();
    };
    match mutate_config(state, |config| {
        let model = config.models.get_mut(&alias).context("model disappeared")?;
        model.strategy = model.strategy.next();
        Ok(())
    }) {
        Ok(()) => format!("STRATEGY // {alias} advanced"),
        Err(error) => format!("STRATEGY ERROR // {error}"),
    }
}

fn execute_command(state: &Arc<AppState>, line: &str) -> Result<String> {
    let words = shell_words::split(line).context("unclosed quote or invalid command")?;
    let Some(command) = words.first().map(String::as_str) else {
        return Ok("READY".into());
    };
    match command {
        "save" => Ok(save_status(state)),
        "reload" => Ok(reload_status(state)),
        "cache" if words.get(1).map(String::as_str) == Some("clear") => {
            state.cache.clear();
            Ok("CACHE // cleared".into())
        }
        "cache" if matches!(words.get(1).map(String::as_str), Some("on" | "off")) => {
            let enabled = words[1] == "on";
            mutate_config(state, |config| {
                config.cache.enabled = enabled;
                Ok(())
            })?;
            Ok(format!(
                "CACHE // {}",
                if enabled { "enabled" } else { "disabled" }
            ))
        }
        "provider" if words.get(1).map(String::as_str) == Some("add") && words.len() == 6 => {
            let name = words[2].clone();
            let protocol = parse_protocol(&words[3])?;
            let provider = Provider {
                protocol,
                base_url: words[4].clone(),
                api_key_env: words[5].clone(),
                ..Provider::default()
            };
            mutate_config(state, |config| {
                if config.providers.contains_key(&name) {
                    anyhow::bail!("provider already exists");
                }
                config.providers.insert(name.clone(), provider.clone());
                Ok(())
            })?;
            Ok(format!("PROVIDER // added {name}"))
        }
        "provider" if words.get(1).map(String::as_str) == Some("remove") && words.len() == 3 => {
            let name = words[2].clone();
            mutate_config(state, |config| {
                if config.models.values().any(|model| {
                    model
                        .targets
                        .iter()
                        .any(|target| target.starts_with(&format!("{name}/")))
                }) {
                    anyhow::bail!("provider is still referenced by a model");
                }
                config.providers.remove(&name).context("unknown provider")?;
                Ok(())
            })?;
            Ok(format!("PROVIDER // removed {name}"))
        }
        "model" if words.get(1).map(String::as_str) == Some("add") && words.len() >= 6 => {
            let alias = words[2].clone();
            let model = Model {
                protocol: parse_protocol(&words[3])?,
                strategy: parse_strategy(&words[4])?,
                targets: words[5..].to_vec(),
                ..Model::default()
            };
            mutate_config(state, |config| {
                if config.models.contains_key(&alias) {
                    anyhow::bail!("model already exists");
                }
                config.models.insert(alias.clone(), model.clone());
                Ok(())
            })?;
            Ok(format!("MODEL // added {alias}"))
        }
        "model" if words.get(1).map(String::as_str) == Some("remove") && words.len() == 3 => {
            let alias = words[2].clone();
            mutate_config(state, |config| {
                config.models.remove(&alias).context("unknown model")?;
                Ok(())
            })?;
            Ok(format!("MODEL // removed {alias}"))
        }
        "enable" | "disable" if words.len() == 2 => {
            let alias = words[1].clone();
            let enabled = command == "enable";
            mutate_config(state, |config| {
                config
                    .models
                    .get_mut(&alias)
                    .context("unknown model")?
                    .enabled = enabled;
                Ok(())
            })?;
            Ok(format!(
                "MODEL // {alias} {}",
                if enabled { "enabled" } else { "disabled" }
            ))
        }
        "strategy" if words.len() == 3 => {
            let alias = words[1].clone();
            let strategy = parse_strategy(&words[2])?;
            mutate_config(state, |config| {
                config
                    .models
                    .get_mut(&alias)
                    .context("unknown model")?
                    .strategy = strategy;
                Ok(())
            })?;
            Ok(format!("STRATEGY // {alias} = {}", strategy.as_str()))
        }
        "route" if words.get(1).map(String::as_str) == Some("add") && words.len() == 4 => {
            let alias = words[2].clone();
            let target = words[3].clone();
            mutate_config(state, |config| {
                let model = config.models.get_mut(&alias).context("unknown model")?;
                if !model.targets.contains(&target) {
                    model.targets.push(target.clone());
                }
                Ok(())
            })?;
            Ok(format!("ROUTE // added {target}"))
        }
        "route" if words.get(1).map(String::as_str) == Some("remove") && words.len() == 4 => {
            let alias = words[2].clone();
            let target = words[3].clone();
            mutate_config(state, |config| {
                let model = config.models.get_mut(&alias).context("unknown model")?;
                model.targets.retain(|candidate| candidate != &target);
                Ok(())
            })?;
            Ok(format!("ROUTE // removed {target}"))
        }
        _ => anyhow::bail!("unknown command or wrong arguments; open HELP with ?"),
    }
}

fn mutate_config(
    state: &Arc<AppState>,
    change: impl FnOnce(&mut crate::config::Config) -> Result<()>,
) -> Result<()> {
    let mut guard = state
        .config
        .write()
        .map_err(|_| anyhow::anyhow!("config lock poisoned"))?;
    let previous = guard.clone();
    change(&mut guard)?;
    if let Err(error) = guard.validate() {
        *guard = previous;
        return Err(error);
    }
    drop(guard);
    state.event(EventLevel::Info, "configuration changed in memory");
    Ok(())
}

fn parse_protocol(value: &str) -> Result<Protocol> {
    match value {
        "openai" => Ok(Protocol::OpenAi),
        "anthropic" => Ok(Protocol::Anthropic),
        _ => anyhow::bail!("protocol must be openai or anthropic"),
    }
}

fn parse_strategy(value: &str) -> Result<RouterStrategy> {
    match value {
        "priority" => Ok(RouterStrategy::Priority),
        "round_robin" => Ok(RouterStrategy::RoundRobin),
        "least_latency" => Ok(RouterStrategy::LeastLatency),
        _ => anyhow::bail!("unknown router strategy"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn test_state() -> Result<Arc<AppState>> {
        std::env::set_var("NEXGATE_TOKEN", "tui-test-token-0123456789");
        Ok(Arc::new(AppState::new(
            Config::default(),
            std::path::PathBuf::from("unused.toml"),
        )?))
    }

    #[test]
    fn command_can_add_provider_and_model_without_shell() -> Result<()> {
        let state = test_state()?;
        execute_command(
            &state,
            "provider add local openai http://127.0.0.1:11434/v1 LOCAL_KEY",
        )?;
        execute_command(&state, "model add auto openai priority local/qwen3")?;
        assert_eq!(state.config_snapshot().models.len(), 1);
        Ok(())
    }

    #[test]
    fn invalid_mutation_rolls_back() -> Result<()> {
        let state = test_state()?;
        assert!(execute_command(&state, "model add broken openai priority missing/model").is_err());
        assert!(state.config_snapshot().models.is_empty());
        Ok(())
    }

    #[test]
    fn renders_ascii_control_plane_offline() -> Result<()> {
        let state = test_state()?;
        let tui = Tui::new(state);
        let backend = ratatui::backend::TestBackend::new(100, 32);
        let mut terminal = Terminal::new(backend)?;
        terminal.draw(|frame| tui.draw(frame))?;
        let rendered: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("NEX"));
        assert!(rendered.contains("LOCAL AI GATEWAY"));
        assert!(rendered.contains("SIGNAL"));
        assert!(rendered.contains("RAM CACHE"));
        Ok(())
    }
}
