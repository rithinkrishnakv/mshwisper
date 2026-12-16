use ratatui::{style::{Color, Modifier, Style}, text::{Line, Span}};
use crate::core::types::{FileTransfer, Message, MessageContent, MessageStatus, TransferStatus};

pub const CYAN: Color = Color::Rgb(0, 229, 255);
pub const CYAN_DIM: Color = Color::Rgb(0, 150, 190);
pub const VIOLET: Color = Color::Rgb(190, 60, 255);
pub const MAGENTA: Color = Color::Rgb(255, 45, 200);
pub const GREEN: Color = Color::Rgb(40, 255, 140);
pub const YELLOW: Color = Color::Rgb(255, 215, 60);
pub const INK: Color = Color::Rgb(225, 240, 255);
pub const DIM: Color = Color::Rgb(110, 130, 170);
pub const FAINT: Color = Color::Rgb(70, 85, 125);
pub const BG: Color = Color::Rgb(2, 6, 18);
pub const PANEL_BG: Color = Color::Rgb(3, 10, 26);
pub const BORDER: Color = Color::Rgb(0, 110, 160);
pub const BORDER_VIOLET: Color = Color::Rgb(120, 40, 190);

/// Render a Message into display Lines, neon concept style:
/// `22:38  Rithin  >  anyone up?  ✓✓`
pub fn message_lines(msg: &Message, self_id: &str, _width: u16) -> Vec<Line<'static>> {
    let ts = msg.timestamp.format("%H:%M").to_string();
    let is_own = msg.sender_id == self_id;
    let tick = if is_own {
        match msg.status {
            MessageStatus::Sending   => Span::styled("  ·", Style::default().fg(DIM)),
            MessageStatus::Sent      => Span::styled("  ✓", Style::default().fg(CYAN)),
            MessageStatus::Delivered => Span::styled("  ✓✓", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
            MessageStatus::Read      => Span::styled("  ✓✓", Style::default().fg(GREEN).add_modifier(Modifier::BOLD)),
            MessageStatus::System    => Span::raw(""),
        }
    } else { Span::raw("") };
    let time = Span::styled(format!("{ts}  "), Style::default().fg(DIM));

    match &msg.content {
        MessageContent::System(text) => vec![Line::from(vec![
            time,
            Span::styled("•  ", Style::default().fg(CYAN_DIM)),
            Span::styled(text.clone(), Style::default().fg(DIM).add_modifier(Modifier::ITALIC)),
        ])],
        MessageContent::Chat(text) => {
            let nc = if is_own { YELLOW } else { nick_color(&msg.sender_nick) };
            vec![Line::from(vec![
                time,
                Span::styled(msg.sender_nick.clone(), Style::default().fg(nc).add_modifier(Modifier::BOLD)),
                Span::styled("  >  ", Style::default().fg(FAINT)),
                Span::styled(text.clone(), Style::default().fg(INK)),
                tick,
            ])]
        }
        MessageContent::Command(cmd) => {
            let sub = if is_own {
                match msg.status {
                    MessageStatus::Sending =>
                        ("» Queued — broadcasts when a peer connects  ·".to_string(), YELLOW),
                    _ => ("» Broadcast sent to connected peers  ✓".to_string(), GREEN),
                }
            } else {
                (format!("» Broadcast from {}  ✓", msg.sender_nick), GREEN)
            };
            vec![
                Line::from(vec![
                    Span::styled("> ", Style::default().fg(VIOLET).add_modifier(Modifier::BOLD)),
                    Span::styled("/cmd ", Style::default().fg(INK).add_modifier(Modifier::BOLD)),
                    Span::styled("broadcast  ", Style::default().fg(YELLOW).add_modifier(Modifier::BOLD)),
                    Span::styled(cmd.clone(), Style::default().fg(MAGENTA)),
                    Span::styled(format!("   {ts}"), Style::default().fg(FAINT)),
                    tick,
                ]),
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(sub.0, Style::default().fg(sub.1)),
                ]),
            ]
        }
        MessageContent::FileOffer { name, size, .. } => vec![Line::from(vec![
            time,
            Span::styled("▣ File offer: ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
            Span::styled(name.clone(), Style::default().fg(INK).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  ({}) from {}", human_size(*size), msg.sender_nick),
                Style::default().fg(DIM)),
            tick,
        ])],
    }
}

/// Inline transfer card for the feed, concept style:
/// `▣ File Transfer: target-scan.log`
/// `███████░░░ 68%`
/// `↔ 1.8 MB / 2.6 MB · ETA: 12s · 1.2 MB/s`
pub fn transfer_lines(t: &FileTransfer, width: u16) -> Vec<Line<'static>> {
    let now = chrono::Utc::now();
    let pct = t.progress_pct();
    let bar_w = (width as usize).saturating_sub(14).clamp(10, 48);
    let filled = (bar_w * pct as usize / 100).min(bar_w);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(bar_w - filled));
    let mut meta = format!("↔ {} / {}", human_size(t.transferred), human_size(t.size));
    if let Some(eta) = t.eta_secs(now) { meta += &format!("  ·  ETA: {}", fmt_duration(eta)); }
    if let Some(sp) = t.speed_bps(now) { meta += &format!("  ·  {}/s", human_size(sp as u64)); }
    meta += &format!("  ·  {}", match t.status {
        TransferStatus::Active => "active", TransferStatus::Pending => "waiting",
        TransferStatus::Complete => "done ✓", TransferStatus::Failed(_) => "failed",
    });
    vec![
        Line::from(vec![
            Span::styled("▣ File Transfer: ", Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
            Span::styled(t.filename.clone(), Style::default().fg(INK).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  {} {}", match t.direction {
                crate::core::types::TransferDirection::Sending => "→",
                crate::core::types::TransferDirection::Receiving => "←",
            }, t.peer_nick), Style::default().fg(DIM)),
        ]),
        Line::from(vec![
            Span::styled(bar, Style::default().fg(CYAN)),
            Span::styled(format!("  {pct}%"), Style::default().fg(CYAN).add_modifier(Modifier::BOLD)),
        ]),
        Line::from(Span::styled(meta, Style::default().fg(DIM))),
    ]
}

pub fn fmt_duration(secs: u64) -> String {
    if secs < 60 { format!("{secs}s") }
    else if secs < 3600 { format!("{}m {:02}s", secs / 60, secs % 60) }
    else { format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60) }
}
pub fn fmt_uptime(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}

fn nick_color(nick: &str) -> Color {
    let h: u32 = nick.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    const P: &[Color] = &[
        Color::Rgb(255, 215, 60), Color::Rgb(0, 229, 255), Color::Rgb(40, 255, 140),
        Color::Rgb(190, 60, 255), Color::Rgb(255, 140, 60), Color::Rgb(80, 255, 220),
        Color::Rgb(255, 100, 180),
    ];
    P[(h as usize) % P.len()]
}

pub fn human_size(bytes: u64) -> String {
    if bytes >= 1 << 30 { format!("{:.1} GB", bytes as f64 / (1 << 30) as f64) }
    else if bytes >= 1 << 20 { format!("{:.1} MB", bytes as f64 / (1 << 20) as f64) }
    else if bytes >= 1 << 10 { format!("{:.0} KB", bytes as f64 / (1 << 10) as f64) }
    else { format!("{bytes} B") }
}

/// Cyan→violet gradient spans, one per char (the logo treatment).
pub fn gradient(text: &str, bold: bool) -> Vec<Span<'static>> {
    let n = text.chars().count().max(1);
    text.chars().enumerate().map(|(i, c)| {
        let t = if n > 1 { i as f32 / (n - 1) as f32 } else { 0.0 };
        let r = (0.0 + (190.0 - 0.0) * t) as u8;
        let g = (229.0 + (60.0 - 229.0) * t) as u8;
        let b = 255u8;
        let mut st = Style::default().fg(Color::Rgb(r, g, b));
        if bold { st = st.add_modifier(Modifier::BOLD); }
        Span::styled(c.to_string(), st)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durations() {
        assert_eq!(fmt_duration(12), "12s");
        assert_eq!(fmt_duration(72), "1m 12s");
        assert_eq!(fmt_uptime(1043), "00:17:23");
    }
    #[test]
    fn gradient_covers_text() {
        assert_eq!(gradient("mshwisper", true).len(), 9);
    }
}
