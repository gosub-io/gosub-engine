//! Gosub metrics CLI - fetches and displays timing stats from a running engine.
//!
//! Usage:
//!   cargo run --example metrics-cli                   # defaults: 127.0.0.1:9090
//!   cargo run --example metrics-cli -- --port 9091
//!   cargo run --example metrics-cli -- --reset        # clear counters
//!   cargo run --example metrics-cli -- --json         # raw JSON output
//!   cargo run --example metrics-cli -- --host 0.0.0.0 --port 9090
//!   cargo run --example metrics-cli -- --watch 2      # poll every 2 seconds
// Example code: panicking on bad input is the desired behavior, as in any test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::time::Duration;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 9090;
    let mut reset = false;
    let mut json_output = false;
    let mut watch_interval: Option<u64> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                if let Some(v) = args.next() {
                    host = v;
                }
            }
            "--port" => {
                if let Some(v) = args.next() {
                    port = v.parse().unwrap_or(port);
                }
            }
            "--reset" => reset = true,
            "--json" => json_output = true,
            "--watch" => {
                watch_interval = args.next().and_then(|s| s.parse().ok()).or(Some(1));
            }
            _ => {}
        }
    }

    let base = format!("http://{host}:{port}");

    loop {
        let path = if reset { "/metrics/reset" } else { "/metrics" };
        let url = format!("{base}{path}");

        let response = if reset {
            post_reset(&host, port).await
        } else {
            fetch(&url).await
        };
        match response {
            Ok(body) => {
                if json_output || reset {
                    println!("{body}");
                } else {
                    print_table(&body);
                }
            }
            Err(e) => {
                eprintln!("error: could not reach {url}: {e}");
                eprintln!("  Is the engine running with metrics::start({port}) called?");
            }
        }

        if reset {
            break;
        }

        match watch_interval {
            Some(secs) => {
                tokio::time::sleep(Duration::from_secs(secs)).await;
                // Clear screen for watch mode
                print!("\x1B[2J\x1B[1;1H");
            }
            None => break,
        }
    }

    Ok(())
}

async fn fetch(url: &str) -> anyhow::Result<String> {
    let body = gosub_sonar::simple_get(&url::Url::parse(url)?).await?;
    Ok(String::from_utf8(body.to_vec())?)
}

/// `POST /metrics/reset` with the header the server requires
/// (`gosub_engine::metrics::RESET_HEADER`, behind the `metrics` feature). Written
/// by hand: the simple fetch API only does GET.
async fn post_reset(host: &str, port: u16) -> anyhow::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[allow(clippy::disallowed_methods)] // a dev tool outside the engine: the metrics endpoint the user names
    let mut stream = tokio::net::TcpStream::connect((host, port)).await?;
    let request =
        format!("POST /metrics/reset HTTP/1.1\r\nHost: {host}:{port}\r\nX-Gosub-Reset: 1\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
    let status = head.lines().next().unwrap_or_default();
    anyhow::ensure!(status.contains(" 200 "), "{status}: {body}");
    Ok(body.to_string())
}

fn print_table(json: &str) {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("failed to parse response: {e}");
            eprintln!("{json}");
            return;
        }
    };

    let Some(namespaces) = v["namespaces"].as_object() else {
        println!("(no metrics recorded yet)");
        return;
    };

    if namespaces.is_empty() {
        println!("(no metrics recorded yet)");
        return;
    }

    // Sort alphabetically for stable output
    let sorted: BTreeMap<_, _> = namespaces.iter().collect();

    let hdr = format!(
        "{:<30} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "Namespace", "Count", "Total", "Min", "Max", "Avg", "p50", "p75", "p95", "p99"
    );
    let sep = "-".repeat(hdr.len());
    println!("{hdr}");
    println!("{sep}");

    for (ns, stats) in &sorted {
        let count = stats["count"].as_u64().unwrap_or(0);
        let total = fmt_us(stats["total_us"].as_u64().unwrap_or(0));
        let min = fmt_us(stats["min_us"].as_u64().unwrap_or(0));
        let max = fmt_us(stats["max_us"].as_u64().unwrap_or(0));
        let avg = fmt_us(stats["avg_us"].as_u64().unwrap_or(0));
        let p50 = fmt_us(stats["p50_us"].as_u64().unwrap_or(0));
        let p75 = fmt_us(stats["p75_us"].as_u64().unwrap_or(0));
        let p95 = fmt_us(stats["p95_us"].as_u64().unwrap_or(0));
        let p99 = fmt_us(stats["p99_us"].as_u64().unwrap_or(0));

        println!(
            "{:<30} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10} {:>10}",
            ns, count, total, min, max, avg, p50, p75, p95, p99
        );
    }
}

fn fmt_us(us: u64) -> String {
    if us < 1_000 {
        format!("{us}µs")
    } else if us < 1_000_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{:.2}s", us as f64 / 1_000_000.0)
    }
}
