mod ibus;

use log::{info, warn};

use bonolith::core::dictionary::Dictionary;
use std::future::poll_fn;
use std::path::PathBuf;
use std::pin::Pin;

fn init_logging() {
    // TODO: File logging disabled due to I/O latency. Re-enable after
    // moving file writes to a background thread.
    // use std::fs;
    // let log_dir = std::env::var("XDG_CACHE_HOME")
    //     .map(PathBuf::from)
    //     .unwrap_or_else(|_| {
    //         let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    //         PathBuf::from(home).join(".cache")
    //     })
    //     .join("bonolith");
    // let _ = fs::create_dir_all(&log_dir);
    // let log_path = log_dir.join("bonolith.log");
    // let file = fs::OpenOptions::new()
    //     .create(true)
    //     .append(true)
    //     .open(&log_path)
    //     .ok()
    //     .map(|f| std::sync::Mutex::new(std::io::LineWriter::new(f)));

    // Stderr: controlled by RUST_LOG (default: info).
    env_logger::Builder::from_default_env()
        .format(move |buf, record| {
            use std::io::Write as _;
            writeln!(buf, "[{} {}] {}", record.level(), record.target(), record.args())
        })
        .init();
}

/// Remove inherited env vars that point at namespaced (snap/flatpak)
/// resources. When bonolith is launched from a snap-packaged terminal
/// (e.g. ghostty), `GDK_PIXBUF_MODULE_FILE` points into the snap's
/// private gdk-pixbuf cache; any GTK subprocess (zenity, the GTK
/// register dialog, etc.) then tries to dlopen the snap's loaders,
/// which were built against a different libc and crash. Clearing the
/// variable here makes subsequent subprocesses fall back to the
/// distribution defaults.
fn sanitize_inherited_env() {
    for var in ["GDK_PIXBUF_MODULE_FILE", "GDK_PIXBUF_MODULEDIR"] {
        if let Ok(val) = std::env::var(var) {
            if val.contains("/snap/") || val.contains("/.snap") {
                // SAFETY: invoked once at startup before any threads
                // could read the environment.
                unsafe { std::env::remove_var(var) };
            }
        }
    }
}

fn print_usage() {
    eprintln!("Usage: bonolith [COMMAND]");
    eprintln!();
    eprintln!("Commands:");
    eprintln!("  (none)              Start the IBus engine");
    eprintln!("  export <file>       Export dictionary to a JSON file");
    eprintln!("  import <file>       Import dictionary from a JSON file");
    eprintln!("  llm <on|off|status> Toggle the local LLM server (bonolith-llm-server)");
    eprintln!("  help                Show this help message");
}

fn llm_systemctl(args: &[&str]) -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
}

fn llm_on() {
    match llm_systemctl(&["enable", "--now", "bonolith-llm-server.service"]) {
        Ok(s) if s.success() => {
            println!(
                "LLM enabled. bonolith-llm-server.service started and will start on login.\n\
                 If you ran `bonolith llm off` earlier in this session (or the\n\
                 server crashed), the running IM has stopped sending scoring\n\
                 requests. Restart it with `ibus-daemon -drx` so the engine\n\
                 reconnects."
            );
        }
        Ok(s) => {
            eprintln!("Error: systemctl exited with status {}", s);
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Error: could not run systemctl: {}", e);
            std::process::exit(1);
        }
    }
}

fn llm_off() {
    let _ = llm_systemctl(&["stop", "bonolith-llm-server.service"]);
    match llm_systemctl(&["disable", "bonolith-llm-server.service"]) {
        Ok(_) => {
            println!(
                "LLM disabled. bonolith-llm-server.service stopped.\n\
                 The running IM detects the missing server on the next\n\
                 keystroke and falls back to the dictionary-only ranker —\n\
                 no IM restart needed."
            );
        }
        Err(e) => {
            eprintln!("Error: could not run systemctl: {}", e);
            std::process::exit(1);
        }
    }
}

fn llm_status() {
    use std::process::Command;
    let read = |action: &str| -> String {
        Command::new("systemctl")
            .args(["--user", action, "bonolith-llm-server.service"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    };
    println!("LLM service status:");
    println!("  active:  {}", read("is-active"));
    println!("  enabled: {}", read("is-enabled"));
}

#[tokio::main]
async fn main() {
    init_logging();
    sanitize_inherited_env();

    let args: Vec<String> = std::env::args().collect();

    match args.get(1).map(|s| s.as_str()) {
        Some("export") => {
            let path = match args.get(2) {
                Some(p) => PathBuf::from(p),
                None => {
                    eprintln!("Error: export requires a file path");
                    eprintln!("Usage: bonolith export <file>");
                    std::process::exit(1);
                }
            };
            let (dict, loaded) = match Dictionary::with_default_store() {
                Ok(dict) => {
                    let count = dict.user_entries().len();
                    (dict, count)
                }
                Err(e) => {
                    eprintln!(
                        "Warning: could not open user dictionary store; \
                         exporting builtin entries only.\n  {}",
                        e
                    );
                    (Dictionary::new(), 0)
                }
            };
            match dict.export(&path) {
                Ok(()) => {
                    println!(
                        "Exported dictionary to {} (builtin + {} user entries)",
                        path.display(),
                        loaded
                    );
                }
                Err(e) => {
                    eprintln!("Error: failed to export dictionary: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Some("import") => {
            let path = match args.get(2) {
                Some(p) => PathBuf::from(p),
                None => {
                    eprintln!("Error: import requires a file path");
                    eprintln!("Usage: bonolith import <file>");
                    std::process::exit(1);
                }
            };
            let mut dict = match Dictionary::with_default_store() {
                Ok(d) => d,
                Err(e) => {
                    eprintln!(
                        "Error: could not open user dictionary store.\n  {}\n\
                         Cannot import without a working store.",
                        e
                    );
                    std::process::exit(1);
                }
            };
            // Per-entry upsert (Devin PR #4 review #1) — the prior
            // `dict.import + sync_user_entries_to_store` combo would
            // overwrite rows the running IBus/Fcitx5 daemon had added
            // since this CLI process started. `import_and_persist`
            // routes each new row through the row-level upsert path.
            match dict.import_and_persist(&path) {
                Ok(added) => {
                    println!(
                        "Imported {} new entries from {}",
                        added,
                        path.display()
                    );
                }
                Err(e) => {
                    eprintln!("Error: failed to import dictionary: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Some("llm") => {
            match args.get(2).map(|s| s.as_str()) {
                Some("on") => llm_on(),
                Some("off") => llm_off(),
                Some("status") | None => llm_status(),
                Some(other) => {
                    eprintln!("Error: unknown llm subcommand '{}'", other);
                    eprintln!("Usage: bonolith llm <on|off|status>");
                    std::process::exit(1);
                }
            }
        }
        Some("help") | Some("--help") | Some("-h") => {
            print_usage();
        }
        Some(cmd) => {
            eprintln!("Error: unknown command '{}'", cmd);
            print_usage();
            std::process::exit(1);
        }
        None => {
            info!("Bonolith - Japanese AI-powered Input Method");
            info!("Starting Bonolith engine...");

            // Warm the shared core (343k-entry trie + LLM health probe) up
            // front so the first CreateEngine from ibus-daemon doesn't have
            // to wait for it. Registering with the daemon and *then* doing
            // a multi-hundred-ms sync init made the first focus_in on some
            // apps drop keystrokes into the raw channel while the engine
            // object was still constructing.
            tokio::task::spawn_blocking(|| {
                let _ = bonolith::engine::SharedCore::global();
            })
            .await
            .ok();

            match ibus::start_ibus_service().await {
                Ok((connection, _control)) => {
                    info!("Bonolith: IBus service started successfully");
                    // `_control` (session-bus org.bonolith.Control) is held for the
                    // loop's lifetime so its bus name stays claimed.
                    //
                    // Drain a MessageStream to detect ibus-daemon going away.
                    // The previous `loop { monitor_activity().await }` never
                    // returned even when the daemon died, so the process
                    // stayed alive as a zombie holding org.bonolith.Control —
                    // any subsequent install (pkill + `ibus-daemon -drx`)
                    // could not reclaim the name and the word-register
                    // force-enable path went silently dead. MessageStream is
                    // a broadcast subscription, so this doesn't steal
                    // messages from the ObjectServer dispatch.
                    use zbus::export::futures_core::Stream;
                    let mut stream = zbus::MessageStream::from(connection.clone());
                    loop {
                        match poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await {
                            Some(Ok(_)) => continue,
                            Some(Err(e)) => {
                                warn!("Bonolith: IBus message stream error: {}", e);
                                break;
                            }
                            None => {
                                info!("Bonolith: IBus connection closed");
                                break;
                            }
                        }
                    }
                    info!("Bonolith: exiting after IBus disconnect");
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("Bonolith: Failed to start IBus service: {}", e);
                    std::process::exit(1);
                }
            }
        }
    }
}
