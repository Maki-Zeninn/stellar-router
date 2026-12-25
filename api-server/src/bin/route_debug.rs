use clap::{Parser, Subcommand};
use serde_json::Value;

#[derive(Parser, Debug)]
#[command(name = "route-debug", about = "CLI tool for debugging stellar-router routes")]
struct Args {
    /// Base URL of the running router API server
    #[arg(long, env = "ROUTER_API_URL", default_value = "http://127.0.0.1:8080")]
    api_url: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List all registered routes from the API server
    List,
    /// Show details for a specific route
    Show {
        /// Route name
        name: String,
    },
    /// Test how a sample path would be normalized/matched locally
    Match {
        /// Sample path to test (e.g. /Users or //files/my%20file.txt)
        path: String,
        /// Registered route patterns to test against (e.g. /routes/{name})
        #[arg(long = "pattern")]
        patterns: Vec<String>,
        /// Enable case-insensitive matching
        #[arg(long, default_value_t = false)]
        case_insensitive: bool,
    },
}

fn normalize_path(path: &str) -> String {
    let mut normalized = String::with_capacity(path.len());
    let mut prev_was_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_was_slash {
                normalized.push(ch);
            }
            prev_was_slash = true;
        } else {
            normalized.push(ch);
            prev_was_slash = false;
        }
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    normalized
}

fn percent_decode_param(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn match_pattern(pattern: &str, path: &str, case_insensitive: bool) -> Option<Vec<(String, String)>> {
    let mut p = normalize_path(path);
    let mut pat = pattern.to_string();
    if case_insensitive {
        p = p.to_ascii_lowercase();
        pat = pat.to_ascii_lowercase();
    }
    let pat_parts: Vec<&str> = pat.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let path_parts: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if pat_parts.len() != path_parts.len() {
        return None;
    }
    let mut params = Vec::new();
    for (pp, sp) in pat_parts.iter().zip(path_parts.iter()) {
        if pp.starts_with('{') && pp.ends_with('}') {
            let name = pp.trim_start_matches('{').trim_end_matches('}').to_string();
            params.push((name, percent_decode_param(sp)));
        } else if pp != sp {
            return None;
        }
    }
    Some(params)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let client = reqwest::Client::new();
    match args.command {
        Command::List => {
            let url = format!("{}/routes", args.api_url.trim_end_matches('/'));
            let resp = client.get(&url).send().await?;
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or_else(|_| Value::Null);
            println!("GET {url} -> {status}");
            if let Some(routes) = body.get("routes").and_then(|v| v.as_array()) {
                println!("routes ({}):", routes.len());
                for r in routes {
                    println!("- {}", r.as_str().unwrap_or(&r.to_string()));
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&body)?);
            }
        }
        Command::Show { name } => {
            let url = format!("{}/routes/{}", args.api_url.trim_end_matches('/'), name);
            let resp = client.get(&url).send().await?;
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or_else(|_| Value::Null);
            println!("GET {url} -> {status}");
            println!("{}", serde_json::to_string_pretty(&body)?);
        }
        Command::Match { path, patterns, case_insensitive } => {
            let normalized = normalize_path(&path);
            let normalized = if case_insensitive { normalized.to_ascii_lowercase() } else { normalized };
            println!("input:      {path}");
            println!("normalized: {normalized}");
            println!("case_insensitive: {case_insensitive}");
            if patterns.is_empty() {
                println!("(no patterns provided; pass --pattern '/routes/{{name}}' to test matching)");
                return Ok(());
            }
            for pat in patterns {
                match match_pattern(&pat, &path, case_insensitive) {
                    Some(params) => {
                        println!("MATCH  {pat}");
                        if params.is_empty() {
                            println!("  params: (none)");
                        } else {
                            for (k, v) in params {
                                println!("  {k} = {v}");
                            }
                        }
                    }
                    None => println!("NO MATCH  {pat}"),
                }
            }
        }
    }
    Ok(())
}
