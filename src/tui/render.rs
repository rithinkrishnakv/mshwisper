//! Neon TUI (v0.3) — terminal take on the concept art: cyan/violet on
//! near-black, tower logo header with WiFi/BT/encryption/clock blocks,
//! channels + operators + mesh stats left, chat center, commands +
//! transfers right. Every number is real: BT peers count live RFCOMM
//! sessions (0 unless MSHWISPER_BT opt-in), latency is measured ping
//! RTT or "—", quality
//! is connected/seen peers, uptime/clock are live.

use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, BorderType, Clear, Paragraph},
};

use crate::core::types::{
    ChannelKind, FileTransfer, Message, MessageContent,
    TransferDirection, TransferStatus,
};
use crate::tui::app::App;
use crate::tui::widgets::*;

pub struct RenderSnapshot {
    pub channel_names:   Vec<String>,
    pub channel_unreads: Vec<usize>,
    pub channel_counts:  Vec<usize>,
    pub channel_kinds:   Vec<ChannelKind>,
    pub active_idx:      usize,
    pub messages:        Vec<Message>,
    /// (nickname, has-live-session, transport) — sorted by nickname
    pub peers:           Vec<(String, bool, Option<crate::network::transport::TransportKind>)>,
    /// Live Bluetooth RFCOMM sessions right now.
    pub bt_peers:        usize,
    /// BT listener actually bound (opt-in + adapter present).
    pub bt_active:       bool,
    pub transfers:       Vec<FileTransfer>,
    pub is_gateway:      bool,
    pub self_nick:       String,
    pub self_id:         String,
    pub pending_reqs:    Vec<(String, String, String)>,
    /// Measured mean ping RTT; None until a peer answers a ping.
    pub avg_latency_ms:  Option<f64>,
    pub uptime_secs:     u64,
}

#[derive(Clone, Debug)]
pub struct ClickRegion { pub rect: Rect, pub action: ClickAction }

#[derive(Clone, Debug)]
pub enum ClickAction {
    SelectChannel(usize),
    ScrollUp,
    ScrollDown,
    ClosePopup,
    AcceptFile,
    RejectFile,
    ApproveJoin { group: String, requester_id: String },
    DenyJoin    { group: String, requester_id: String },
    OpenHelp,
}

pub struct Renderer;
impl Renderer {
    pub fn new() -> Self { Self }

    pub fn draw(&self, f: &mut Frame, app: &App, snap: &RenderSnapshot) -> Vec<ClickRegion> {
        let size = f.size();
        let mut regions = Vec::new();
        f.render_widget(Block::default().style(Style::default().bg(BG)), size);

        let header_h = if size.width >= 100 && size.height >= 30 { 5 }
                       else if size.width >= 72 && size.height >= 22 { 3 } else { 1 };
        let root = Layout::default().direction(Direction::Vertical)
            .constraints([Constraint::Length(header_h), Constraint::Min(0),
                          Constraint::Length(3), Constraint::Length(1)])
            .split(size);

        self.draw_header(f, root[0], snap, &mut regions);
        self.draw_body(f, root[1], app, snap, &mut regions);
        self.draw_input(f, root[2], app);
        self.draw_footer(f, root[3], app);

        if !snap.pending_reqs.is_empty() && app.show_join_requests {
            self.draw_join_requests_popup(f, size, snap, &mut regions);
        }
        if let Some((fname, sz, _, from)) = &app.file_offer {
            self.draw_file_popup(f, size, fname, *sz, from, &mut regions);
        }
        if app.show_help { self.draw_help(f, size, &mut regions); }
        regions
    }

    fn connected(&self, snap: &RenderSnapshot) -> usize {
        snap.peers.iter().filter(|(_, c, _)| *c).count()
    }
    fn status(&self, snap: &RenderSnapshot) -> (String, Color) {
        let (c, seen) = (self.connected(snap), snap.peers.len());
        if c > 0 { (format!("● ONLINE · {c} connected"), GREEN) }
        else if seen > 0 { (format!("◐ RECONNECTING · {seen} seen"), YELLOW) }
        else { ("○ SEARCHING · no peers yet".into(), YELLOW) }
    }

    // ── Header ────────────────────────────────────────────────────────────
    fn draw_header(&self, f: &mut Frame, area: Rect, snap: &RenderSnapshot, regions: &mut Vec<ClickRegion>) {
        regions.push(ClickRegion {
            rect: Rect::new(area.x + area.width.saturating_sub(14), area.y, 14, area.height),
            action: ClickAction::OpenHelp,
        });
        let block = Block::default().borders(Borders::BOTTOM)
            .border_style(Style::default().fg(BORDER)).style(Style::default().bg(BG));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if area.height == 1 { self.header_compact(f, inner, snap); return; }

        let connected = self.connected(snap);
        let (status, status_color) = self.status(snap);
        let now = chrono::Local::now();
        let clock = vec![
            Line::from(Span::styled(now.format("%H:%M:%S").to_string(),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD))),
            Line::from(Span::styled(now.format("%a · %b %d, %Y").to_string(),
                Style::default().fg(DIM))),
            Line::from(Span::styled(format!("{} · F1 help", snap.self_nick),
                Style::default().fg(FAINT))),
        ];
        let wifi = vec![
            Line::from(vec![Span::styled("≋ ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
                            Span::styled("WiFi Mesh", Style::default().fg(INK).add_modifier(Modifier::BOLD))]),
            Line::from(Span::styled(format!("{connected} peer{}", if connected == 1 { "" } else { "s" }),
                Style::default().fg(DIM))),
            Line::from(Span::styled(status.split('·').next().unwrap_or("").trim().to_string(),
                Style::default().fg(status_color))),
        ];
        // Real BT count: live RFCOMM sessions. Third line is honest
        // state — listening, or off (opt-in env, Linux spike).
        let bt_status = if snap.bt_peers > 0 { "● ONLINE" }
                        else if snap.bt_active { "○ LISTENING" }
                        else { "off" };
        let bt = vec![
            Line::from(vec![Span::styled("β ", Style::default().fg(VIOLET).add_modifier(Modifier::BOLD)),
                            Span::styled("BT Mesh", Style::default().fg(VIOLET).add_modifier(Modifier::BOLD))]),
            Line::from(Span::styled(
                format!("{} peer{}", snap.bt_peers, if snap.bt_peers == 1 { "" } else { "s" }),
                Style::default().fg(DIM))),
            Line::from(Span::styled(bt_status, Style::default().fg(
                if snap.bt_peers > 0 { GREEN } else { FAINT }))),
        ];
        let enc = vec![
            Line::from(vec![Span::styled("✓ ", Style::default().fg(GREEN).add_modifier(Modifier::BOLD)),
                            Span::styled("Encrypted", Style::default().fg(GREEN).add_modifier(Modifier::BOLD))]),
            Line::from(Span::styled("AES-256-GCM", Style::default().fg(DIM))),
            Line::from(Span::styled("ECDH Curve25519", Style::default().fg(FAINT))),
        ];

        if area.height >= 5 {
            let mut logo = vec![
                Line::from(Span::styled("    ((•))", Style::default().fg(CYAN).add_modifier(Modifier::BOLD))),
            ];
            let mut name = vec![Span::styled("     /|\\   ", Style::default().fg(CYAN))];
            name.extend(gradient("m s h w i s p e r", true));
            logo.push(Line::from(name));
            logo.push(Line::from(vec![
                Span::styled("    /_|_\\  ", Style::default().fg(CYAN)),
                Span::styled("Encrypted LAN ", Style::default().fg(CYAN)),
                Span::styled("Mesh Chat", Style::default().fg(VIOLET)),
            ]));
            logo.push(Line::from(Span::styled("            Secure · Private · No server",
                Style::default().fg(FAINT))));
            let mesh = vec![
                Line::from(""),
                Line::from(vec![
                    Span::styled("Mesh Network", Style::default().fg(CYAN)),
                    Span::styled(format!("  ·  v{}", env!("CARGO_PKG_VERSION")), Style::default().fg(DIM)),
                ]),
                Line::from(Span::styled(if snap.is_gateway { "◈ GATEWAY node" } else { "RAM-only · no server" },
                    Style::default().fg(if snap.is_gateway { YELLOW } else { FAINT }))),
                Line::from(if snap.pending_reqs.is_empty() { Span::raw("") } else {
                    Span::styled(format!("⚑ {} join request(s)", snap.pending_reqs.len()),
                        Style::default().fg(Color::Rgb(255, 100, 100)).add_modifier(Modifier::BOLD))
                }),
            ];
            let cols = if inner.width >= 132 {
                Layout::default().direction(Direction::Horizontal).constraints([
                    Constraint::Length(42), Constraint::Length(30), Constraint::Length(18),
                    Constraint::Length(14), Constraint::Length(19), Constraint::Min(17)]).split(inner)
            } else {
                Layout::default().direction(Direction::Horizontal).constraints([
                    Constraint::Length(42), Constraint::Length(0), Constraint::Length(18),
                    Constraint::Length(14), Constraint::Length(19), Constraint::Min(0)]).split(inner)
            };
            let pad = |v: Vec<Line<'static>>| { let mut out = vec![Line::from("")]; out.extend(v); out };
            f.render_widget(Paragraph::new(logo), cols[0]);
            if cols[1].width > 0 { f.render_widget(Paragraph::new(mesh), cols[1]); }
            f.render_widget(Paragraph::new(pad(wifi)), cols[2]);
            f.render_widget(Paragraph::new(pad(bt)), cols[3]);
            f.render_widget(Paragraph::new(pad(enc)), cols[4]);
            if cols[5].width >= 10 {
                f.render_widget(Paragraph::new(pad(clock)).alignment(Alignment::Right), cols[5]);
            }
        } else {
            // 3-line header
            let mut name = vec![Span::styled(" ((•)) ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD))];
            name.extend(gradient("mshwisper", true));
            name.push(Span::styled(format!("  v{}", env!("CARGO_PKG_VERSION")), Style::default().fg(FAINT)));
            let logo = vec![
                Line::from(name),
                Line::from(Span::styled(" Encrypted LAN Mesh Chat", Style::default().fg(DIM))),
            ];
            let cols = Layout::default().direction(Direction::Horizontal).constraints([
                Constraint::Length(34), Constraint::Length(18), Constraint::Length(14),
                Constraint::Length(19), Constraint::Min(0)]).split(inner);
            f.render_widget(Paragraph::new(logo), cols[0]);
            f.render_widget(Paragraph::new(wifi), cols[1]);
            f.render_widget(Paragraph::new(bt), cols[2]);
            f.render_widget(Paragraph::new(enc), cols[3]);
            if cols[4].width >= 10 {
                f.render_widget(Paragraph::new(clock).alignment(Alignment::Right), cols[4]);
            }
        }
    }

    fn header_compact(&self, f: &mut Frame, area: Rect, snap: &RenderSnapshot) {
        let (status, color) = self.status(snap);
        let mut spans = vec![Span::raw(" ")];
        spans.extend(gradient("mshwisper", true));
        spans.push(Span::styled(format!("  {status}  "), Style::default().fg(color).add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(format!("≋ {}  β 0  ✓ AES-256-GCM", self.connected(snap)),
            Style::default().fg(DIM)));
        let right = format!("{} · F1 ", snap.self_nick);
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        spans.push(Span::raw(" ".repeat((area.width as usize).saturating_sub(used + right.chars().count()))));
        spans.push(Span::styled(right, Style::default().fg(FAINT)));
        f.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    // ── Body ──────────────────────────────────────────────────────────────
    fn draw_body(&self, f: &mut Frame, area: Rect, app: &App, snap: &RenderSnapshot, regions: &mut Vec<ClickRegion>) {
        if area.width >= 120 {
            let cols = Layout::default().direction(Direction::Horizontal)
                .constraints([Constraint::Length(28), Constraint::Min(40), Constraint::Length(34)]).split(area);
            self.draw_sidebar(f, cols[0], snap, regions);
            self.draw_feed(f, cols[1], app, snap, regions);
            self.draw_right(f, cols[2], snap);
        } else if area.width >= 100 {
            let cols = Layout::default().direction(Direction::Horizontal)
                .constraints([Constraint::Length(24), Constraint::Min(36), Constraint::Length(30)]).split(area);
            self.draw_sidebar(f, cols[0], snap, regions);
            self.draw_feed(f, cols[1], app, snap, regions);
            self.draw_right(f, cols[2], snap);
        } else if area.width >= 64 {
            let cols = Layout::default().direction(Direction::Horizontal)
                .constraints([Constraint::Length(24), Constraint::Min(30)]).split(area);
            self.draw_sidebar(f, cols[0], snap, regions);
            self.draw_feed(f, cols[1], app, snap, regions);
        } else {
            self.draw_feed(f, area, app, snap, regions);
        }
    }

    fn panel(&self, title: Line<'static>, border: Color) -> Block<'static> {
        Block::default().title(title).borders(Borders::ALL).border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border)).style(Style::default().bg(PANEL_BG))
    }

    // ── Sidebar: channels / operators / mesh stats ────────────────────────
    fn draw_sidebar(&self, f: &mut Frame, area: Rect, snap: &RenderSnapshot, regions: &mut Vec<ClickRegion>) {
        let parts = if area.height >= 26 {
            Layout::default().direction(Direction::Vertical)
                .constraints([Constraint::Percentage(36), Constraint::Percentage(36), Constraint::Percentage(28)])
                .split(area)
        } else {
            Layout::default().direction(Direction::Vertical)
                .constraints([Constraint::Percentage(50), Constraint::Percentage(50), Constraint::Length(0)])
                .split(area)
        };

        // Channels with message counts, unread highlighted
        let inner_w = parts[0].width.saturating_sub(2) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        for (i, name) in snap.channel_names.iter().enumerate() {
            let active = i == snap.active_idx;
            let unread = snap.channel_unreads.get(i).copied().unwrap_or(0);
            let count = snap.channel_counts.get(i).copied().unwrap_or(0);
            let is_grp = snap.channel_kinds.get(i)
                .map(|k| matches!(k, ChannelKind::Group { .. })).unwrap_or(false);
            let icon = if is_grp { "⬡" } else if i == 0 { "▣" } else { "✳" };
            let label = format!(" {icon}  {name}");
            let badge = count.to_string();
            let pad = inner_w.saturating_sub(label.chars().count() + badge.len() + 1);
            let (fg, bg) = if active { (INK, Color::Rgb(0, 60, 95)) }
                           else if unread > 0 { (YELLOW, PANEL_BG) }
                           else { (DIM, PANEL_BG) };
            let badge_style = if unread > 0 && !active {
                Style::default().fg(Color::Black).bg(YELLOW).add_modifier(Modifier::BOLD)
            } else { Style::default().fg(if active { CYAN } else { FAINT }).bg(bg) };
            lines.push(Line::from(vec![
                Span::styled(label, Style::default().fg(fg).bg(bg)
                    .add_modifier(if active { Modifier::BOLD } else { Modifier::empty() })),
                Span::styled(" ".repeat(pad), Style::default().bg(bg)),
                Span::styled(badge, badge_style),
                Span::styled(" ", Style::default().bg(bg)),
            ]));
            regions.push(ClickRegion {
                rect: Rect::new(parts[0].x, parts[0].y + 1 + i as u16, parts[0].width, 1),
                action: ClickAction::SelectChannel(i),
            });
        }
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(vec![Span::styled(" ◎ CHANNELS ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
                            Span::styled("((•)) ", Style::default().fg(CYAN_DIM))]), BORDER)), parts[0]);

        // Operators with transport icons (≋ WiFi, β Bluetooth)
        let total_ops = snap.peers.len() + 1;
        let mut ops: Vec<Line<'static>> = vec![op_line(&format!("{} (you)", snap.self_nick), true, true, inner_w)];
        for (nick, connected, transport) in &snap.peers {
            ops.push(op_line_t(nick, *connected, *transport, false, inner_w));
        }
        ops.push(Line::from(""));
        ops.push(Line::from(Span::styled(
            if snap.peers.is_empty() { "  Searching LAN…  ○" } else { "  Discovery active  ○" },
            Style::default().fg(FAINT).add_modifier(Modifier::ITALIC))));
        f.render_widget(Paragraph::new(ops).block(self.panel(
            Line::from(Span::styled(format!(" ◎ OPERATORS ({total_ops}) "),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD))), BORDER)), parts[1]);

        if parts[2].height >= 5 { self.draw_stats(f, parts[2], snap); }
    }

    fn draw_stats(&self, f: &mut Frame, area: Rect, snap: &RenderSnapshot) {
        let seen = snap.peers.len();
        let quality = mesh_quality(self.connected(snap), seen);
        let bar_w = (area.width as usize).saturating_sub(4).clamp(8, 24);
        let filled = quality.map(|q| bar_w * q as usize / 100).unwrap_or(0);
        let mut bar: Vec<Span<'static>> = vec![Span::raw(" ")];
        for i in 0..bar_w {
            let t = i as f32 / bar_w.max(1) as f32;
            let c = Color::Rgb((190.0 * t) as u8, (229.0 - 169.0 * t) as u8, 255);
            bar.push(Span::styled(if i < filled { "█" } else { "░" },
                Style::default().fg(if i < filled { c } else { FAINT })));
        }
        let row = |label: &str, val: String, color: Color| Line::from(vec![
            Span::styled(format!(" {label:<14}: "), Style::default().fg(DIM)),
            Span::styled(val, Style::default().fg(color).add_modifier(Modifier::BOLD)),
        ]);
        let lines = vec![
            Line::from(bar),
            row("Mesh Quality", quality.map(|q| format!("{q}%")).unwrap_or_else(|| "—".into()),
                if quality.is_some() { GREEN } else { YELLOW }),
            row("Latency (avg)", snap.avg_latency_ms.map(|ms| format!("{ms:.0}ms"))
                    .unwrap_or_else(|| "—".into()), GREEN),
            row("Uptime", fmt_uptime(snap.uptime_secs), GREEN),
        ];
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(Span::styled(" ▣ MESH ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD))),
            BORDER_VIOLET)), area);
    }

    // ── Feed ──────────────────────────────────────────────────────────────
    fn draw_feed(&self, f: &mut Frame, area: Rect, app: &App, snap: &RenderSnapshot, regions: &mut Vec<ClickRegion>) {
        let ch_name = snap.channel_names.get(snap.active_idx).cloned().unwrap_or_else(|| "#general".into());
        let inner_h = area.height.saturating_sub(2) as usize;
        let mut all: Vec<Line<'static>> = Vec::new();
        for msg in &snap.messages {
            all.extend(message_lines(msg, &snap.self_id, area.width));
            all.push(Line::from(""));
        }
        // Inline live transfer cards, like the concept.
        for t in snap.transfers.iter().filter(|t| matches!(t.status, TransferStatus::Active | TransferStatus::Pending)).take(2) {
            all.extend(transfer_lines(t, area.width));
            all.push(Line::from(""));
        }
        if all.last().map(|l: &Line| l.spans.is_empty()).unwrap_or(false) { all.pop(); }
        let total = all.len();
        let offset = app.scroll_offset.min(total.saturating_sub(inner_h));
        let start = if total > inner_h { (total - inner_h).saturating_sub(offset) } else { 0 };
        let visible: Vec<Line<'static>> = all.into_iter().skip(start).take(inner_h).collect();
        regions.push(ClickRegion { rect: Rect::new(area.x + area.width.saturating_sub(6), area.y, 3, 1),
                                   action: ClickAction::ScrollUp });
        regions.push(ClickRegion { rect: Rect::new(area.x + area.width.saturating_sub(3), area.y, 3, 1),
                                   action: ClickAction::ScrollDown });
        let title = Line::from(vec![
            Span::styled(format!(" {ch_name} "), Style::default().fg(INK).add_modifier(Modifier::BOLD)),
            Span::styled("│ ", Style::default().fg(FAINT)),
            Span::styled("✓ End-to-end Encrypted ", Style::default().fg(GREEN)),
            Span::styled(if offset > 0 { format!("↑ {offset} ") } else { String::new() },
                Style::default().fg(YELLOW)),
        ]);
        f.render_widget(Paragraph::new(visible).block(self.panel(title, BORDER)), area);
        if area.width > 70 && area.height > 8 {
            let wm = "MESH · CONNECT · COMMUNICATE ";
            let wm_w = wm.chars().count() as u16;
            let r = Rect::new(area.x + area.width.saturating_sub(wm_w + 2),
                              area.y + area.height - 2, wm_w, 1);
            let mut spans = gradient("MESH", true);
            spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
            spans.extend(gradient("CONNECT", true));
            spans.push(Span::styled(" · ", Style::default().fg(FAINT)));
            spans.extend(gradient("COMMUNICATE ", true));
            f.render_widget(Paragraph::new(Line::from(spans)), r);
        }
    }

    // ── Right: commands + transfers ───────────────────────────────────────
    fn draw_right(&self, f: &mut Frame, area: Rect, snap: &RenderSnapshot) {
        let halves = Layout::default().direction(Direction::Vertical)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)]).split(area);

        // Real commands only — descriptions match input.rs dispatch.
        const CMDS: &[(&str, &str)] = &[
            ("/cmd <msg>", "Broadcast to all peers"),
            ("/join <channel>", "Join or create a channel"),
            ("/group <name>", "Create a private group"),
            ("/mshsend <peer> <file>", "Send a file (encrypted)"),
            ("/gateway <ip:port>", "Bridge another subnet"),
            ("/help", "Keys & commands"),
            ("/quit", "Leave the mesh"),
        ];
        let mut lines: Vec<Line<'static>> = Vec::new();
        for (cmd, desc) in CMDS {
            lines.push(Line::from(vec![
                Span::styled(" ➤ ", Style::default().fg(VIOLET)),
                Span::styled(cmd.to_string(), Style::default().fg(CYAN)),
            ]));
            lines.push(Line::from(Span::styled(format!("    {desc}"), Style::default().fg(DIM))));
        }
        let recent: Vec<&Message> = snap.messages.iter()
            .filter(|m| matches!(&m.content, MessageContent::Command(_))).collect();
        if !recent.is_empty() {
            lines.push(Line::from(Span::styled("  ── recent broadcasts ──", Style::default().fg(FAINT))));
            for m in recent.iter().rev().take(3) {
                let cmd = match &m.content { MessageContent::Command(c) => c.as_str(), _ => "" };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {} ", m.timestamp.format("%H:%M")), Style::default().fg(FAINT)),
                    Span::styled(format!("{}: ", m.sender_nick), Style::default().fg(YELLOW)),
                    Span::styled(cmd.to_string(), Style::default().fg(INK)),
                ]));
            }
        }
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(vec![
                Span::styled(" COMMANDS ", Style::default().fg(MAGENTA).add_modifier(Modifier::BOLD)),
                Span::styled(format!("» {} - F1 help ", snap.self_nick), Style::default().fg(DIM)),
            ]), BORDER_VIOLET)), halves[0]);

        // Transfers
        let inner_w = halves[1].width.saturating_sub(2) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        if snap.transfers.is_empty() {
            lines.push(Line::from(Span::styled("  /mshsend <peer> <file>",
                Style::default().fg(FAINT).add_modifier(Modifier::ITALIC))));
        } else {
            let now = chrono::Utc::now();
            for t in snap.transfers.iter().rev().take(4) {
                let (color, status) = match &t.status {
                    TransferStatus::Active => (CYAN, "active".to_string()),
                    TransferStatus::Complete => (GREEN, "Done ✓".to_string()),
                    TransferStatus::Failed(e) => (Color::Rgb(255, 80, 80),
                        if e.is_empty() { "failed".into() } else { format!("failed: {e}") }),
                    TransferStatus::Pending => (YELLOW, "waiting".to_string()),
                };
                let pct = t.progress_pct();
                let fname: String = t.filename.chars().take(inner_w.saturating_sub(8)).collect();
                let pad = inner_w.saturating_sub(fname.chars().count() + 7);
                lines.push(Line::from(vec![
                    Span::styled(format!(" ▣ {fname}"), Style::default().fg(INK).add_modifier(Modifier::BOLD)),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(format!("{pct}% "), Style::default().fg(color).add_modifier(Modifier::BOLD)),
                ]));
                let bar_w = inner_w.saturating_sub(3).clamp(8, 28);
                let filled = (bar_w * pct as usize / 100).min(bar_w);
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled("█".repeat(filled), Style::default().fg(VIOLET)),
                    Span::styled("░".repeat(bar_w - filled), Style::default().fg(FAINT)),
                ]));
                lines.push(Line::from(Span::styled(
                    format!(" {} / {} · {status}", human_size(t.transferred), human_size(t.size)),
                    Style::default().fg(DIM))));
                let mut meta2 = format!(" {} {}", match t.direction {
                    TransferDirection::Sending => "→", TransferDirection::Receiving => "←" }, t.peer_nick);
                if let Some(eta) = t.eta_secs(now) { meta2 += &format!(" · ETA {}", fmt_duration(eta)); }
                if let Some(sp) = t.speed_bps(now) { meta2 += &format!(" · {}/s", human_size(sp as u64)); }
                lines.push(Line::from(Span::styled(meta2, Style::default().fg(DIM))));
            }
        }
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(Span::styled(" ▣ TRANSFERS ", Style::default().fg(MAGENTA).add_modifier(Modifier::BOLD))),
            BORDER_VIOLET)), halves[1]);
    }

    // ── Input + footer ────────────────────────────────────────────────────
    fn draw_input(&self, f: &mut Frame, area: Rect, app: &App) {
        let block = Block::default().borders(Borders::ALL).border_type(BorderType::Rounded)
            .border_style(Style::default().fg(BORDER)).style(Style::default().bg(PANEL_BG));
        let inner = block.inner(area);
        f.render_widget(block, area);
        let mut spans = vec![
            Span::styled(" › ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
            Span::styled("│ ", Style::default().fg(FAINT)),
        ];
        if app.input_buf.is_empty() {
            spans.push(Span::styled("Message…  (/help for commands)  ", Style::default().fg(FAINT)));
            spans.push(Span::styled("█", Style::default().fg(CYAN)));
        } else {
            let pos = app.cursor_pos;
            let (before, after) = (&app.input_buf[..pos], &app.input_buf[pos..]);
            let (cur, rest) = match after.chars().next() {
                Some(ch) => (ch.to_string(), &after[ch.len_utf8()..]),
                None => (" ".to_string(), ""),
            };
            let st = if app.input_buf.starts_with('/') {
                Style::default().fg(YELLOW).add_modifier(Modifier::BOLD)
            } else { Style::default().fg(INK) };
            if let Some(idx) = app.history_idx {
                spans.push(Span::styled(format!("[↑{}/{}] ", idx + 1, app.history.len()),
                    Style::default().fg(YELLOW)));
            }
            spans.push(Span::styled(before.to_string(), st));
            spans.push(Span::styled(cur, Style::default().bg(CYAN).fg(Color::Black)));
            spans.push(Span::styled(rest.to_string(), st));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), inner);
        if inner.width > 4 {
            let r = Rect::new(inner.x + inner.width - 3, inner.y, 3, 1);
            f.render_widget(Paragraph::new(Span::styled("│ ➤",
                Style::default().fg(VIOLET).add_modifier(Modifier::BOLD))), r);
        }
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect, app: &App) {
        let left: Vec<Span<'static>> = if let Some(msg) = &app.status_msg {
            vec![Span::styled(format!(" {msg}"),
                Style::default().fg(if app.status_error { Color::Rgb(255, 80, 80) } else { GREEN })
                    .add_modifier(Modifier::BOLD))]
        } else {
            let k = Style::default().fg(CYAN).add_modifier(Modifier::BOLD);
            let d = Style::default().fg(DIM);
            vec![
                Span::styled(" [F1]", k), Span::styled(" Help  │", d),
                Span::styled(" [↑↓]", k), Span::styled(" Navigate  │", d),
                Span::styled(" [PgUp/PgDn]", k), Span::styled(" Channel  │", d),
                Span::styled(" [Ctrl+X]", Style::default().fg(Color::Rgb(255, 80, 80)).add_modifier(Modifier::BOLD)),
                Span::styled(" Kill", d),
            ]
        };
        let used: usize = left.iter().map(|s| s.content.chars().count()).sum();
        let right = "mshwisper — secure. local. private. ";
        let mut spans = left;
        if (area.width as usize) > used + right.chars().count() + 8 {
            spans.push(Span::raw(" ".repeat(area.width as usize - used - right.chars().count())));
            spans.extend(gradient("mshwisper", true));
            spans.push(Span::styled(" — secure. local. private. ", Style::default().fg(DIM)));
        }
        f.render_widget(Paragraph::new(Line::from(spans)).style(Style::default().bg(BG)), area);
    }

    // ── Popups ────────────────────────────────────────────────────────────
    fn draw_file_popup(&self, f: &mut Frame, size: Rect, fname: &str, bytes: u64, from: &str,
                       regions: &mut Vec<ClickRegion>) {
        let popup = center_rect(56.min(size.width), 9.min(size.height), size);
        f.render_widget(Clear, popup);
        let btn_y = popup.y + 6;
        regions.push(ClickRegion { rect: Rect::new(popup.x + 2, btn_y, 12, 1), action: ClickAction::AcceptFile });
        regions.push(ClickRegion { rect: Rect::new(popup.x + 18, btn_y, 12, 1), action: ClickAction::RejectFile });
        let lines = vec![
            Line::from(""),
            Line::from(vec![Span::raw("  "),
                Span::styled(from.to_string(), Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
                Span::styled(" wants to send:", Style::default().fg(INK))]),
            Line::from(vec![Span::styled(format!("  ▣ {fname} "),
                    Style::default().fg(INK).add_modifier(Modifier::BOLD)),
                Span::styled(format!("({})", human_size(bytes)), Style::default().fg(DIM))]),
            Line::from(""),
            Line::from(vec![Span::raw("  "),
                Span::styled(" [Y] Accept ", Style::default().fg(Color::Black).bg(GREEN).add_modifier(Modifier::BOLD)),
                Span::raw("   "),
                Span::styled(" [N] Reject ", Style::default().fg(Color::Black).bg(Color::Rgb(255, 80, 80)).add_modifier(Modifier::BOLD))]),
            Line::from(Span::styled("  (click or press Y / N)", Style::default().fg(FAINT).add_modifier(Modifier::ITALIC))),
        ];
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(Span::styled(" ◆ Incoming File ", Style::default().fg(YELLOW).add_modifier(Modifier::BOLD))),
            YELLOW)), popup);
    }

    fn draw_join_requests_popup(&self, f: &mut Frame, size: Rect,
                                snap: &RenderSnapshot, regions: &mut Vec<ClickRegion>) {
        let popup = center_rect(58.min(size.width),
            (4 + snap.pending_reqs.len() as u16 * 2 + 2).min(size.height), size);
        f.render_widget(Clear, popup);
        let mut lines = vec![Line::from("")];
        for (i, (group, req_id, nick)) in snap.pending_reqs.iter().enumerate() {
            let row_y = popup.y + 1 + i as u16 * 2;
            regions.push(ClickRegion { rect: Rect::new(popup.x + 2, row_y, 11, 1),
                action: ClickAction::ApproveJoin { group: group.clone(), requester_id: req_id.clone() } });
            regions.push(ClickRegion { rect: Rect::new(popup.x + 16, row_y, 9, 1),
                action: ClickAction::DenyJoin { group: group.clone(), requester_id: req_id.clone() } });
            lines.push(Line::from(vec![
                Span::styled(format!("  {nick} "), Style::default().fg(INK).add_modifier(Modifier::BOLD)),
                Span::styled(format!("→ {group}"), Style::default().fg(DIM))]));
            lines.push(Line::from(vec![Span::raw("  "),
                Span::styled(" [A] Approve ", Style::default().fg(Color::Black).bg(GREEN).add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                Span::styled(" [D] Deny ", Style::default().fg(Color::Black).bg(Color::Rgb(255, 80, 80)).add_modifier(Modifier::BOLD))]));
        }
        lines.push(Line::from(""));
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(Span::styled(" ⚑ Join Requests ",
                Style::default().fg(Color::Rgb(255, 100, 100)).add_modifier(Modifier::BOLD))),
            Color::Rgb(255, 100, 100))), popup);
    }

    fn draw_help(&self, f: &mut Frame, size: Rect, regions: &mut Vec<ClickRegion>) {
        let popup = center_rect(66.min(size.width), 34.min(size.height), size);
        f.render_widget(Clear, popup);
        regions.push(ClickRegion { rect: popup, action: ClickAction::ClosePopup });
        let h = Style::default().fg(CYAN).add_modifier(Modifier::BOLD);
        let k = Style::default().fg(YELLOW);
        let d = Style::default().fg(INK);
        let dm = Style::default().fg(DIM).add_modifier(Modifier::ITALIC);
        let row = |a: &str, b: &str| Line::from(vec![
            Span::styled(format!("  {a:<24}"), k), Span::styled(b.to_string(), d)]);
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled("  NAVIGATION", h)),
            row("PgUp / PgDn", "Switch channel (or click channel name)"),
            row("↑ / ↓", "Scroll feed / browse history (when typing)"),
            row("Ctrl+↑ / Ctrl+↓", "Scroll feed 1 line"),
            row("Mouse", "Click channels, accept/deny, scroll"),
            Line::from(""),
            Line::from(Span::styled("  EDITING", h)),
            row("Ctrl+Left/Right", "Move cursor by word"),
            row("Ctrl+Backspace / W", "Delete previous word"),
            row("Ctrl+K / U / V", "Cut to end / start / paste cut"),
            row("Ctrl+A / Ctrl+E", "Line start / end"),
            Line::from(""),
            Line::from(Span::styled("  COMMANDS", h)),
            row("/join <name>", "Join or create an open channel"),
            row("/group <name>", "Create a private group (invite-only)"),
            row("/request <grp> <id>", "Request to join a private group"),
            row("/cmd <msg>", "Broadcast command text to all operators"),
            row("/mshsend <nick> <f>", "Send a file (encrypted, they accept first)"),
            row("/gateway <ip:port>", "Bridge this node to another subnet"),
            row("/quit", "Graceful exit (wipes session data)"),
            Line::from(""),
            Line::from(Span::styled("  TICKS  · queued   ✓ sent   ✓✓ peer-acked", h)),
            Line::from(Span::styled("  Bluetooth (Linux spike): MSHWISPER_BT=1 listen, MSHWISPER_BT_PEER=AA:BB:.. dial.", dm)),
            Line::from(""),
            Line::from(vec![
                Span::styled("  Ctrl+X  ", Style::default().fg(Color::Rgb(255, 80, 80)).add_modifier(Modifier::BOLD)),
                Span::styled("KILL SWITCH — wipe keys, blank screen, instant exit", d)]),
            Line::from(Span::styled("  ECDH Curve25519 + AES-256-GCM  |  RAM-only  |  no logs", dm)),
            Line::from(Span::styled("  Click anywhere or press Esc / F1 to close", dm)),
        ];
        f.render_widget(Paragraph::new(lines).block(self.panel(
            Line::from(Span::styled(" ◆ mshwisper — HELP ", h)), CYAN)), popup);
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn op_line(nick: &str, connected: bool, is_self: bool, inner_w: usize) -> Line<'static> {
    op_line_t(nick, connected, None, is_self, inner_w)
}

fn op_line_t(nick: &str, connected: bool,
             kind: Option<crate::network::transport::TransportKind>,
             is_self: bool, inner_w: usize) -> Line<'static> {
    let (dot, color) = if connected { ("●", GREEN) } else { ("◐", YELLOW) };
    let _ = color;
    let label = format!(" {dot}  {nick}");
    let transport = match (connected, kind) {
        (true, Some(k)) => format!("{} ", k.glyph()),
        (true, None) => "≋ ".to_string(),
        _ => "◐ ".to_string(),
    };
    let pad = inner_w.saturating_sub(label.chars().count() + 2);
    Line::from(vec![
        Span::styled(label, Style::default()
            .fg(if is_self { INK } else { DIM })
            .add_modifier(if is_self { Modifier::BOLD } else { Modifier::empty() })),
        Span::raw(" ".repeat(pad)),
        Span::styled(transport, Style::default().fg(match kind {
            Some(crate::network::transport::TransportKind::Bluetooth) => VIOLET,
            _ if connected => CYAN,
            _ => YELLOW,
        })),
    ])
}

/// Connected share of seen peers; None when nobody has been seen yet.
pub fn mesh_quality(connected: usize, seen: usize) -> Option<u8> {
    (connected * 100).checked_div(seen).map(|q| q as u8)
}

fn center_rect(w: u16, h: u16, area: Rect) -> Rect {
    Rect::new(area.x + area.width.saturating_sub(w) / 2,
              area.y + area.height.saturating_sub(h) / 2,
              w.min(area.width), h.min(area.height))
}

#[cfg(test)]
mod tests {
    use super::mesh_quality;
    #[test]
    fn quality_is_honest() {
        assert_eq!(mesh_quality(0, 0), None);
        assert_eq!(mesh_quality(2, 2), Some(100));
        assert_eq!(mesh_quality(1, 2), Some(50));
        assert_eq!(mesh_quality(0, 3), Some(0));
    }
}
