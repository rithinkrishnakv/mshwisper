#![allow(dead_code)]
#![allow(unused_variables)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::borrow_deref_ref)]
#![allow(clippy::collapsible_if)]
#![allow(clippy::while_let_loop)]
#![allow(clippy::collapsible_match)]
#![allow(clippy::unnecessary_unwrap)]

mod core;
mod crypto;
mod network;
mod tui;

use anyhow::Result;
use std::io::{self, Write};
use tokio::sync::mpsc;
use uuid::Uuid;

use core::{events::{NetEvent, UiCommand}, state::AppState};
use network::mesh::Mesh;
use tui::app::App;

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("mshwisper {} — zero-config encrypted LAN mesh chat", env!("CARGO_PKG_VERSION"));
        println!();
        println!("USAGE:");
        println!("  mshwisper [nickname]        start (prompts for a nickname if omitted)");
        println!("  mshwisper --help            this help");
        println!("  mshwisper --version         version");
        println!();
        println!("ENV:");
        println!("  MSHWISPER_NICK              nickname (same as the argument)");
        println!("  MSHWISPER_TCP_PORT          session port   (default 47801)");
        println!("  MSHWISPER_DISCOVERY_PORT    discovery port (default 47800)");
        println!("  MSHWISPER_PEER              dial ip:port directly (VPN / no broadcast)");
        println!("  MSHWISPER_BT=1              Bluetooth RFCOMM listen (Linux spike)");
        println!("  MSHWISPER_BT_PEER           dial paired BT device AA:BB:CC:DD:EE:FF");
        println!();
        println!("Peers on the same LAN find each other automatically. Press F1");
        println!("inside the app for keys and commands. Ctrl+X = instant kill.");
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("mshwisper {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    print!("\x1b[2J\x1b[H");
    println!("  \x1b[38;2;80;180;255;1m◆ mshwisper\x1b[0m  \x1b[38;2;120;120;160mv{}\x1b[0m", env!("CARGO_PKG_VERSION"));
    println!("  \x1b[38;2;150;150;190mEncrypted LAN mesh chat — no server, no accounts, RAM only.\x1b[0m");
    println!();

    let env_hint = detect_env();
    if !env_hint.is_empty() {
        println!("  \x1b[38;2;255;200;60m{}\x1b[0m", env_hint);
        println!();
    }

    // Nickname from arg / env skips the prompt (and the press-enter gate).
    let supplied = args.into_iter().find(|a| !a.starts_with('-'))
        .or_else(|| std::env::var("MSHWISPER_NICK").ok())
        .map(|n| n.trim().to_string())
        .filter(|n| valid_nick(n));
    let nickname = match supplied {
        Some(n) => n,
        None => loop {
            print!("  \x1b[38;2;80;180;255mNickname:\x1b[0m ");
            io::stdout().flush()?;
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            let nick = input.trim().to_string();
            if valid_nick(&nick) { break nick; }
            println!("  \x1b[31m1-24 chars, alphanumeric / _ / - only.\x1b[0m");
        },
    };

    let node_id = Uuid::new_v4().to_string();
    let local_ip = network::discovery::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".into());

    println!("  \x1b[38;2;80;255;160m●\x1b[0m {}  \x1b[38;2;90;90;130mnode {} · {} · UDP :{} · TCP :{}\x1b[0m",
        nickname, &node_id[..8], local_ip,
        network::discovery::discovery_port(), network::session::tcp_port());
    println!("  \x1b[38;2;90;90;130mSearching the LAN for peers…  F1 = help, Ctrl+X = kill.\x1b[0m");
    println!();

    let (net_event_tx, net_event_rx) = mpsc::channel::<NetEvent>(512);
    let (ui_cmd_tx,   ui_cmd_rx)     = mpsc::channel::<UiCommand>(256);

    let state = AppState::new(node_id.clone(), nickname.clone());

    {
        let mesh_state = state.clone();
        let (mesh, _sd) = Mesh::new(mesh_state, net_event_tx, ui_cmd_rx);
        tokio::spawn(async move {
            if let Err(e) = mesh.run().await {
                eprintln!("Mesh error: {e}");
            }
        });
    }

    let mut app = App::new(state, net_event_rx, ui_cmd_tx);
    app.run().await?;
    Ok(())
}

fn valid_nick(nick: &str) -> bool {
    !nick.is_empty() && nick.len() <= 24
        && nick.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

fn detect_env() -> &'static str {
    // Termux sets TERMUX_VERSION or PREFIX=/data/data/com.termux/files/usr
    if std::env::var("TERMUX_VERSION").is_ok()
        || std::env::var("PREFIX").map(|p| p.contains("termux")).unwrap_or(false)
    {
        return "Termux detected. Ensure you have: pkg install rust openssl";
    }
    // Windows
    #[cfg(target_os = "windows")]
    { return "Windows detected. Run in Windows Terminal for best color support."; }
    ""
}
