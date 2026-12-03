//! collie: `herdr atlas`, die Brücke zwischen collie und Atlas.
//!
//! Liest den Stand über den lokalen Socket, schickt ihn per HTTPS an Atlas
//! (`POST /api/collie/stand`), holt Aufträge per Long-Poll ab, legt sie dem
//! Master mit `chat.order` in die Inbox und quittiert sie. Die Verbindung geht
//! nur von diesem Rechner aus. Siehe docs/specs/atlas-bridge.md und ADR-0002
//! im Atlas-Repo.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::api::schema::{
    ChatOrderParams, ChatUserInboxParams, EmptyParams, Method, PaneListParams, Request,
};

/// Standard-Adresse von Atlas, wenn `ATLAS_URL` fehlt.
const DEFAULT_URL: &str = "https://atlas.pa.lit-systems.de";
/// Token-Datei im work-Kontext.
const DEFAULT_ENV_FILE: &str = ".config/secrets/work/atlas-collie.env";
/// Wie oft die Brücke collie liest.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(3);
/// Spätestens so oft meldet sich die Brücke, auch ohne Änderung.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Wartezeit nach `403 collie_aus`.
const OFF_RETRY: Duration = Duration::from_secs(300);
/// Wartezeit, solange der collie-Server nicht läuft.
const COLLIE_RETRY: Duration = Duration::from_secs(5);
/// Höchste Wartezeit beim Backoff.
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Long-Poll in Sekunden, wenn Atlas kein `warteMax` nennt.
const DEFAULT_WAIT: u64 = 15;
/// Exit-Code, wenn der Token nicht mehr gilt. Die systemd-Unit startet dann
/// nicht neu.
const EXIT_REAUTH: i32 = 3;

// Grenzen aus dem API-Schema v1 (#107, Kommentar 6270).
const MAX_CHILDREN: usize = 200;
const MAX_INBOX: usize = 500;
const MAX_FORMS: usize = 100;
const MAX_QUESTIONS: usize = 50;
const MAX_OPTIONS: usize = 50;
const MAX_TITLE: usize = 300;
const MAX_STATUS: usize = 40;
const MAX_INBOX_TEXT: usize = 20_000;
const MAX_QUESTION_TEXT: usize = 5_000;
const MAX_REASON: usize = 500;
/// Atlas nimmt höchstens 512 KiB; etwas Luft für Escapes.
const MAX_BODY: usize = 500 * 1024;
/// Größere Formular-Dateien liest die Brücke nicht.
const MAX_FORM_FILE: u64 = 256 * 1024;

pub(super) fn run_atlas_command(args: &[String]) -> std::io::Result<i32> {
    let options = match Options::parse(args.get(1..).unwrap_or_default()) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            print_help();
            return Ok(2);
        }
    };
    match args.first().map(String::as_str) {
        Some("run") => run(&options),
        Some("status") => status(&options),
        Some("probe") => probe(&options),
        Some("stand") => print_stand(&options),
        Some("help" | "--help" | "-h") => {
            print_help();
            Ok(0)
        }
        _ => {
            print_help();
            Ok(2)
        }
    }
}

fn print_help() {
    eprintln!("herdr atlas commands:");
    eprintln!("  herdr atlas run [--env-file PATH] [--root DIR]... [--master WORKSPACE]");
    eprintln!("  herdr atlas status [--env-file PATH]");
    eprintln!("  herdr atlas probe [--env-file PATH] [--warte SECONDS]");
    eprintln!("  herdr atlas stand [--root DIR]...");
    eprintln!();
    eprintln!("Token: ATLAS_COLLIE_TOKEN and ATLAS_URL from the environment (systemd");
    eprintln!("EnvironmentFile), otherwise from ~/{DEFAULT_ENV_FILE}. Read once at start.");
}

// ---- Optionen -----------------------------------------------------------

#[derive(Debug, Default)]
struct Options {
    env_file: Option<PathBuf>,
    roots: Vec<PathBuf>,
    master: Option<String>,
    wait: Option<u64>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let mut value = || {
                iter.next()
                    .cloned()
                    .ok_or_else(|| format!("{arg} needs a value"))
            };
            match arg.as_str() {
                "--env-file" => options.env_file = Some(PathBuf::from(value()?)),
                "--root" => options.roots.push(PathBuf::from(value()?)),
                "--master" => options.master = Some(value()?),
                "--warte" => {
                    options.wait = Some(
                        value()?
                            .parse()
                            .map_err(|_| "--warte needs whole seconds".to_owned())?,
                    );
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        Ok(options)
    }

    /// Nur Chats unter diesen Verzeichnissen gehen an Atlas; Standard `~/git`.
    fn roots(&self) -> Vec<PathBuf> {
        if !self.roots.is_empty() {
            return self.roots.clone();
        }
        home()
            .map(|home| vec![home.join("git")])
            .unwrap_or_default()
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn log(message: impl std::fmt::Display) {
    eprintln!("herdr atlas: {message}");
}

// ---- Token ----------------------------------------------------------------

/// Adresse und Token. `Debug` zeigt den Token nicht.
struct Credentials {
    url: String,
    token: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// Lädt Adresse und Token einmal beim Start. Fehlermeldungen nennen nie
/// einen Wert.
fn load_credentials(env_file: Option<&Path>) -> Result<Credentials, String> {
    let from_env = |key: &str| std::env::var(key).ok().filter(|value| !value.is_empty());
    let (url, token) =
        if let Some(token) = from_env("ATLAS_COLLIE_TOKEN").filter(|_| env_file.is_none()) {
            (from_env("ATLAS_URL"), token)
        } else {
            let path = match env_file {
                Some(path) => path.to_path_buf(),
                None => home().ok_or("HOME is not set")?.join(DEFAULT_ENV_FILE),
            };
            let content = std::fs::read_to_string(&path)
                .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
            let values = parse_env_file(&content);
            let token = values
                .get("ATLAS_COLLIE_TOKEN")
                .cloned()
                .filter(|token| !token.is_empty())
                .ok_or_else(|| format!("{} has no ATLAS_COLLIE_TOKEN", path.display()))?;
            (values.get("ATLAS_URL").cloned(), token)
        };
    let url = url
        .unwrap_or_else(|| DEFAULT_URL.to_owned())
        .trim_end_matches('/')
        .to_owned();
    if !allowed_url(&url) {
        return Err("ATLAS_URL must use https (http only for localhost)".into());
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("ATLAS_COLLIE_TOKEN contains whitespace".into());
    }
    Ok(Credentials { url, token })
}

fn allowed_url(url: &str) -> bool {
    url.starts_with("https://")
        || url.starts_with("http://localhost")
        || url.starts_with("http://127.0.0.1")
}

/// `KEY=VALUE`-Zeilen; Kommentare, `export` und Anführungszeichen erlaubt.
fn parse_env_file(content: &str) -> HashMap<String, String> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| {
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            let value = [('"', '"'), ('\'', '\'')]
                .iter()
                .find_map(|(open, close)| {
                    value
                        .strip_prefix(*open)
                        .and_then(|value| value.strip_suffix(*close))
                })
                .unwrap_or(value);
            Some((key.trim().to_owned(), value.to_owned()))
        })
        .collect()
}

// ---- HTTP über curl ---------------------------------------------------------

/// HTTP-Antwort.
#[derive(Debug)]
struct HttpResponse {
    status: u16,
    body: String,
}

/// Ein Wert für eine curl-Konfigurationsdatei, in Anführungszeichen.
fn curl_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for c in value.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// curl-Konfiguration für eine Anfrage. Sie geht über stdin an curl, damit
/// der Token nie in der Kommandozeile steht.
fn curl_config(
    credentials: &Credentials,
    method: &str,
    path: &str,
    body: Option<&str>,
    max_time: Duration,
) -> String {
    let mut config = String::new();
    let mut line = |key: &str, value: &str| {
        config.push_str(key);
        config.push_str(" = ");
        config.push_str(&curl_quote(value));
        config.push('\n');
    };
    line("url", &format!("{}{path}", credentials.url));
    line("request", method);
    line("max-time", &max_time.as_secs().max(1).to_string());
    line("connect-timeout", "10");
    line(
        "header",
        &format!("Authorization: Bearer {}", credentials.token),
    );
    line("header", "Accept: application/json");
    line(
        "user-agent",
        &format!("herdr-atlas/{}", env!("CARGO_PKG_VERSION")),
    );
    line("write-out", "\n%{http_code}");
    if let Some(body) = body {
        line("header", "Content-Type: application/json");
        line("data-binary", body);
    }
    config.push_str("silent\nshow-error\n");
    config
}

fn http(
    credentials: &Credentials,
    method: &str,
    path: &str,
    body: Option<&str>,
    max_time: Duration,
) -> Result<HttpResponse, String> {
    let mut child = Command::new("curl")
        .args(["-q", "--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("cannot start curl: {err}"))?;
    let config = curl_config(credentials, method, path, body, max_time);
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(config.as_bytes())
            .map_err(|err| format!("cannot write to curl: {err}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("curl failed: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{method} {path}: {}",
            stderr.trim().lines().last().unwrap_or("curl failed")
        ));
    }
    let (body, status) = stdout.rsplit_once('\n').unwrap_or(("", &stdout));
    let status = status
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("{method} {path}: no http status"))?;
    Ok(HttpResponse {
        status,
        body: body.to_owned(),
    })
}

// ---- Atlas-Client nach API-Schema v1 ---------------------------------------

/// Fehler einer Atlas-Anfrage, gruppiert nach dem, was die Brücke tun soll.
#[derive(Debug, PartialEq, Eq)]
enum AtlasError {
    /// 401: Token fehlt, ist widerrufen oder abgelaufen; neu koppeln.
    Reauth(String),
    /// 403 `collie_aus`: Schalter in den Einstellungen ist aus.
    Off,
    /// 400, 404, 409, 413 und andere 4xx: nicht wiederholen.
    Rejected {
        status: u16,
        code: String,
        message: String,
    },
    /// Netz, 5xx: mit Backoff wiederholen.
    Retry(String),
}

impl std::fmt::Display for AtlasError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reauth(code) => write!(
                f,
                "token rejected ({code}); pair again in Atlas under /einstellungen"
            ),
            Self::Off => write!(f, "collie is switched off in Atlas (collie_aus)"),
            Self::Rejected {
                status,
                code,
                message,
            } => write!(f, "rejected with {status} {code}: {message}"),
            Self::Retry(message) => write!(f, "{message}"),
        }
    }
}

fn classify(response: HttpResponse) -> Result<serde_json::Value, AtlasError> {
    let body = serde_json::from_str::<serde_json::Value>(&response.body).ok();
    let field = |name: &str| {
        body.as_ref()
            .and_then(|body| body.get(name))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match response.status {
        200..=299 => body.ok_or_else(|| AtlasError::Retry("response is not json".into())),
        401 => Err(AtlasError::Reauth(field("code"))),
        403 if field("code") == "collie_aus" => Err(AtlasError::Off),
        // 403 ohne `collie_aus` behandelt die Brücke wie einen ungültigen
        // Token, denn der Token darf nichts anderes.
        403 => Err(AtlasError::Reauth(field("code"))),
        status @ 400..=499 => Err(AtlasError::Rejected {
            status,
            code: field("code"),
            message: field("error"),
        }),
        status => Err(AtlasError::Retry(format!(
            "http {status} {}",
            field("code")
        ))),
    }
}

/// Auftrag aus `GET /api/collie/auftraege`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
struct Order {
    id: u64,
    art: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    von: String,
    #[serde(default)]
    formular: Option<String>,
}

struct Atlas {
    credentials: Credentials,
}

impl Atlas {
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        max_time: Duration,
    ) -> Result<serde_json::Value, AtlasError> {
        let response =
            http(&self.credentials, method, path, body, max_time).map_err(AtlasError::Retry)?;
        classify(response)
    }

    /// `GET /api/collie/geraet`
    fn device(&self) -> Result<serde_json::Value, AtlasError> {
        self.call("GET", "/api/collie/geraet", None, Duration::from_secs(20))
    }

    /// `POST /api/collie/stand` mit Stand oder Heartbeat.
    fn push(&self, body: &str) -> Result<serde_json::Value, AtlasError> {
        self.call(
            "POST",
            "/api/collie/stand",
            Some(body),
            Duration::from_secs(30),
        )
    }

    /// `GET /api/collie/auftraege?warte=N`
    fn orders(&self, wait: u64) -> Result<Vec<Order>, AtlasError> {
        let value = self.call(
            "GET",
            &format!("/api/collie/auftraege?warte={wait}"),
            None,
            Duration::from_secs(wait + 20),
        )?;
        let orders = value
            .get("auftraege")
            .cloned()
            .unwrap_or(serde_json::Value::Array(Vec::new()));
        serde_json::from_value(orders).map_err(|err| AtlasError::Retry(format!("auftraege: {err}")))
    }

    /// `POST /api/collie/auftraege/<id>/quittung`
    fn acknowledge(&self, id: u64, ack: &Ack) -> Result<(), AtlasError> {
        let body = serde_json::to_string(ack)
            .map_err(|err| AtlasError::Retry(format!("quittung: {err}")))?;
        self.call(
            "POST",
            &format!("/api/collie/auftraege/{id}/quittung"),
            Some(&body),
            Duration::from_secs(20),
        )
        .map(|_| ())
    }
}

/// Quittung eines Auftrags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Ack {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    grund: Option<String>,
}

impl Ack {
    fn delivered() -> Self {
        Self {
            status: "zugestellt",
            grund: None,
        }
    }

    fn rejected(reason: impl Into<String>) -> Self {
        Self {
            status: "abgelehnt",
            grund: Some(truncate(&reason.into(), MAX_REASON)),
        }
    }
}

// ---- Stand ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Stand {
    v: u8,
    collie: CollieInfo,
    children: Vec<StandChild>,
    inbox: Vec<StandInboxEntry>,
    formulare: Vec<StandForm>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct CollieInfo {
    version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct StandChild {
    id: String,
    titel: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct StandInboxEntry {
    id: String,
    art: String,
    titel: String,
    chat: String,
    wichtig: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    zeit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// Hilft Atlas beim Zähler; unbekannte Felder ignoriert Atlas sonst.
    offen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct StandForm {
    id: String,
    titel: String,
    chat: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    zeit: Option<String>,
    fragen: Vec<FormQuestion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FormQuestion {
    id: String,
    text: String,
    optionen: Vec<String>,
    mehrfach: bool,
}

/// Was collie über den Socket liefert.
struct Snapshot {
    workspaces: Vec<serde_json::Value>,
    panes: Vec<serde_json::Value>,
    user_inbox: Vec<serde_json::Value>,
}

fn socket_request(id: &str, method: Method) -> Result<serde_json::Value, String> {
    let response = super::send_request(&Request {
        id: format!("cli:atlas:{id}"),
        method,
    })
    .map_err(|err| format!("collie: {err}"))?;
    if let Some(error) = response.get("error") {
        return Err(format!("collie {id}: {error}"));
    }
    Ok(response)
}

fn read_snapshot() -> Result<Snapshot, String> {
    let list = |response: serde_json::Value, pointer: &str| {
        response
            .pointer(pointer)
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let workspaces = list(
        socket_request("workspaces", Method::WorkspaceList(EmptyParams {}))?,
        "/result/workspaces",
    );
    let panes = list(
        socket_request(
            "panes",
            Method::PaneList(PaneListParams { workspace_id: None }),
        )?,
        "/result/panes",
    );
    let user_inbox = list(
        socket_request(
            "user-inbox",
            Method::ChatUserInbox(ChatUserInboxParams {
                workspace_id: None,
                caller_pane_id: None,
                all: true,
            }),
        )?,
        "/result/user_inbox",
    );
    Ok(Snapshot {
        workspaces,
        panes,
        user_inbox,
    })
}

fn str_field<'a>(value: &'a serde_json::Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => {
            let mut text = text[..cut].to_owned();
            text.pop();
            text.push('…');
            text
        }
        None => text.to_owned(),
    }
}

/// Unix-Millisekunden als ISO 8601 in UTC.
fn iso(millis: u64) -> Option<String> {
    let nanos = i128::from(millis).checked_mul(1_000_000)?;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// Verzeichnis eines Chats: Haupt-Repo eines Worktrees, sonst `cwd` seines
/// ersten Panes.
fn chat_dir<'a>(
    workspace: &'a serde_json::Value,
    panes: &'a [serde_json::Value],
) -> Option<&'a str> {
    let repo_root = str_field(workspace, "/worktree/repo_root");
    if !repo_root.is_empty() {
        return Some(repo_root);
    }
    let id = str_field(workspace, "/workspace_id");
    panes
        .iter()
        .find(|pane| str_field(pane, "/workspace_id") == id)
        .map(|pane| str_field(pane, "/cwd"))
        .filter(|cwd| !cwd.is_empty())
}

/// Nur Chats aus Arbeitsrepos gehen an Atlas (ADR-0002, Entscheidung 3).
fn is_work_chat(
    workspace: &serde_json::Value,
    panes: &[serde_json::Value],
    roots: &[PathBuf],
) -> bool {
    chat_dir(workspace, panes).is_some_and(|dir| {
        let dir = Path::new(dir);
        roots.iter().any(|root| dir.starts_with(root))
    })
}

fn child_status(workspace: &serde_json::Value) -> &'static str {
    if workspace.get("stopped_agent").is_some() {
        return "gestoppt";
    }
    match str_field(workspace, "/agent_status") {
        "working" => "arbeitet",
        "blocked" => "blockiert",
        "done" => "fertig",
        "idle" => "wartet",
        _ => "unbekannt",
    }
}

/// Erster Issue-Link im Auftrag.
fn issue_link(assignment: &str) -> Option<String> {
    static ISSUE: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    ISSUE
        .get_or_init(|| regex::Regex::new(r#"https://[^\s<>()\[\]"'`]+/issues/\d+"#).ok())
        .as_ref()?
        .find(assignment)
        .map(|found| found.as_str().to_owned())
}

/// Fragen eines Formulars im Format des Skills `formular`: je Frage ein
/// Abschnitt `## F1. …`, Optionen als `- [ ]`, Antwortzeilen mit `>`.
fn parse_form(markdown: &str) -> Vec<FormQuestion> {
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    let mut preamble = Vec::new();
    for line in markdown.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            sections.push((heading.trim().to_owned(), Vec::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        } else if !line.starts_with("# ") {
            preamble.push(line);
        }
    }
    if sections.is_empty() && preamble.iter().any(|line| !line.trim().is_empty()) {
        sections.push((String::new(), preamble));
    }
    sections
        .into_iter()
        .take(MAX_QUESTIONS)
        .enumerate()
        .map(|(index, (heading, body))| {
            let (number, heading) = question_number(&heading);
            let mut text = heading.to_owned();
            let mut options = Vec::new();
            let mut body_text = Vec::new();
            for line in body {
                let trimmed = line.trim_start();
                if let Some(option) = option_text(trimmed) {
                    if options.len() < MAX_OPTIONS {
                        options.push(truncate(option, MAX_TITLE));
                    }
                } else if !trimmed.starts_with('>') {
                    body_text.push(line);
                }
            }
            let body_text = body_text.join("\n");
            let body_text = body_text.trim();
            if !body_text.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(body_text);
            }
            FormQuestion {
                id: format!("q{}", number.unwrap_or(index + 1)),
                text: truncate(&text, MAX_QUESTION_TEXT),
                optionen: options,
                mehrfach: false,
            }
        })
        .collect()
}

/// `F3. Frage?` liefert `(Some(3), "Frage?")`.
fn question_number(heading: &str) -> (Option<usize>, &str) {
    let Some(rest) = heading.strip_prefix('F') else {
        return (None, heading);
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    let Ok(number) = rest[..digits].parse::<usize>() else {
        return (None, heading);
    };
    let rest = rest[digits..]
        .trim_start_matches(['.', ':', ')'])
        .trim_start();
    (Some(number), rest)
}

fn option_text(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))?;
    ["[ ] ", "[x] ", "[X] "]
        .iter()
        .find_map(|box_| rest.strip_prefix(box_))
        .map(str::trim)
}

/// Baut den Stand aus dem Socket-Snapshot. `read_form` liest eine
/// Formular-Datei; Pfade selbst gehen nie an Atlas.
fn build_stand(
    snapshot: &Snapshot,
    roots: &[PathBuf],
    read_form: impl Fn(&str) -> Option<String>,
) -> Stand {
    let work = |workspace_id: &str| {
        snapshot
            .workspaces
            .iter()
            .find(|ws| str_field(ws, "/workspace_id") == workspace_id)
            .is_some_and(|ws| is_work_chat(ws, &snapshot.panes, roots))
    };

    let children = snapshot
        .workspaces
        .iter()
        .filter(|ws| str_field(ws, "/team/role") == "child")
        .filter(|ws| is_work_chat(ws, &snapshot.panes, roots))
        .take(MAX_CHILDREN)
        .map(|ws| {
            let status = child_status(ws);
            let since = if status == "arbeitet" {
                ws.get("working_since")
            } else {
                ws.get("attention_since")
            };
            StandChild {
                id: str_field(ws, "/workspace_id").to_owned(),
                titel: truncate(str_field(ws, "/label"), MAX_TITLE),
                status: truncate(status, MAX_STATUS),
                issue: issue_link(str_field(ws, "/team/assignment")),
                seit: since.and_then(serde_json::Value::as_u64).and_then(iso),
            }
        })
        .collect();

    let mut entries = snapshot
        .user_inbox
        .iter()
        .filter(|entry| work(str_field(entry, "/workspace_id")))
        .filter(|entry| {
            // Erledigte Formulare und Wizards braucht Atlas nicht mehr.
            let task = matches!(str_field(entry, "/kind"), "formular" | "wizard");
            !(task && entry.get("finished").and_then(serde_json::Value::as_bool) == Some(true))
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| {
        std::cmp::Reverse(
            entry
                .get("at")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
        )
    });

    let mut inbox = Vec::new();
    let mut forms = Vec::new();
    for entry in entries.into_iter().take(MAX_INBOX) {
        let kind = str_field(entry, "/kind");
        let flag = |key: &str| entry.get(key).and_then(serde_json::Value::as_bool) == Some(true);
        let chat = str_field(entry, "/workspace_id").to_owned();
        let id = format!(
            "{chat}-{}",
            entry
                .get("id")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        );
        let title = truncate(str_field(entry, "/title"), MAX_TITLE);
        let zeit = entry
            .get("at")
            .and_then(serde_json::Value::as_u64)
            .and_then(iso);
        let text = match kind {
            // Wizards nur als Hinweis, Formulare stehen unter `formulare`.
            "wizard" | "formular" => None,
            _ => {
                Some(truncate(str_field(entry, "/text"), MAX_INBOX_TEXT)).filter(|t| !t.is_empty())
            }
        };
        if kind == "formular" && forms.len() < MAX_FORMS {
            let questions = entry
                .get("path")
                .and_then(serde_json::Value::as_str)
                .and_then(&read_form)
                .map(|markdown| parse_form(&markdown))
                .unwrap_or_default();
            forms.push(StandForm {
                id: id.clone(),
                titel: title.clone(),
                chat: chat.clone(),
                zeit: zeit.clone(),
                fragen: questions,
            });
        }
        let open = if matches!(kind, "formular" | "wizard") {
            !flag("finished")
        } else {
            !flag("read")
        };
        inbox.push(StandInboxEntry {
            id,
            art: truncate(kind, MAX_STATUS),
            titel: title,
            chat,
            wichtig: flag("important"),
            zeit,
            text,
            offen: open,
        });
    }

    Stand {
        v: 1,
        collie: CollieInfo {
            version: truncate(env!("CARGO_PKG_VERSION"), 40),
        },
        children,
        inbox,
        formulare: forms,
    }
}

/// Liest eine Formular-Datei, wenn sie nicht zu groß ist.
fn read_form_file(path: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FORM_FILE {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Serialisiert den Stand und hält Atlas' Grenze von 512 KiB ein: erst die
/// Inbox-Texte kürzen, dann die ältesten Einträge weglassen.
fn stand_body(mut stand: Stand) -> String {
    let body = |stand: &Stand| serde_json::to_string(stand).unwrap_or_default();
    let mut json = body(&stand);
    if json.len() <= MAX_BODY {
        return json;
    }
    for entry in &mut stand.inbox {
        if let Some(text) = &entry.text {
            entry.text = Some(truncate(text, 2_000));
        }
    }
    json = body(&stand);
    while json.len() > MAX_BODY && (!stand.inbox.is_empty() || !stand.formulare.is_empty()) {
        stand.inbox.pop();
        stand.formulare.pop();
        json = body(&stand);
    }
    json
}

fn heartbeat_body() -> String {
    r#"{"v":1,"heartbeat":true}"#.to_owned()
}

// ---- Befehle ------------------------------------------------------------------

fn print_stand(options: &Options) -> std::io::Result<i32> {
    let snapshot = match read_snapshot() {
        Ok(snapshot) => snapshot,
        Err(err) => {
            log(err);
            return Ok(1);
        }
    };
    let stand = build_stand(&snapshot, &options.roots(), read_form_file);
    println!(
        "{}",
        serde_json::to_string_pretty(&stand).unwrap_or_default()
    );
    Ok(0)
}

fn connect(options: &Options) -> Result<Atlas, i32> {
    match load_credentials(options.env_file.as_deref()) {
        Ok(credentials) => Ok(Atlas { credentials }),
        Err(err) => {
            log(err);
            Err(2)
        }
    }
}

fn exit_code(err: &AtlasError) -> i32 {
    match err {
        AtlasError::Reauth(_) => EXIT_REAUTH,
        _ => 1,
    }
}

fn status(options: &Options) -> std::io::Result<i32> {
    let atlas = match connect(options) {
        Ok(atlas) => atlas,
        Err(code) => return Ok(code),
    };
    match atlas.device() {
        Ok(device) => {
            println!("url\t{}", atlas.credentials.url);
            println!("login\t{}", str_field(&device, "/login"));
            println!("geraet\t{}", str_field(&device, "/geraet/name"));
            println!("gueltigBis\t{}", str_field(&device, "/gueltigBis"));
            println!(
                "warteMax\t{}",
                device
                    .get("warteMax")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(DEFAULT_WAIT)
            );
            Ok(0)
        }
        Err(err) => {
            log(&err);
            Ok(exit_code(&err))
        }
    }
}

/// Misst, wie lange ein Long-Poll durch Application Gateway und nginx hält.
fn probe(options: &Options) -> std::io::Result<i32> {
    let atlas = match connect(options) {
        Ok(atlas) => atlas,
        Err(code) => return Ok(code),
    };
    let wait = options.wait.unwrap_or(25);
    let started = Instant::now();
    let response = http(
        &atlas.credentials,
        "GET",
        &format!("/api/collie/auftraege?warte={wait}"),
        None,
        Duration::from_secs(wait + 30),
    );
    let elapsed = started.elapsed().as_secs_f64();
    match response {
        Ok(response) => {
            println!("warte\t{wait}");
            println!("status\t{}", response.status);
            println!("sekunden\t{elapsed:.1}");
            if response.status == 504 || response.status == 502 {
                println!("ergebnis\tabgebrochen nach {elapsed:.1} s, Timeout liegt darunter");
            } else if (200..300).contains(&response.status) && elapsed + 1.0 < wait as f64 {
                println!("ergebnis\tAtlas hat warte gekappt (warteMax), Timeout nicht gemessen");
            } else if (200..300).contains(&response.status) {
                println!("ergebnis\thält {elapsed:.1} s");
            }
            Ok(i32::from(!(200..300).contains(&response.status)))
        }
        Err(err) => {
            println!("sekunden\t{elapsed:.1}");
            log(err);
            Ok(1)
        }
    }
}

/// Gemeinsamer Zustand der beiden Schleifen.
struct Shared {
    stop: AtomicBool,
    exit: AtomicI32,
}

impl Shared {
    fn stop_with(&self, code: i32) {
        self.exit.store(code, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Schläft in kleinen Schritten, damit ein Stopp schnell greift.
    fn sleep(&self, duration: Duration) {
        let until = Instant::now() + duration;
        while !self.stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(200).min(until - Instant::now()));
        }
    }
}

/// Meldet eine Meldung nur, wenn sie sich ändert, damit das Journal nicht
/// alle 3 s dieselbe Zeile bekommt.
#[derive(Default)]
struct QuietLog {
    last: Option<String>,
}

impl QuietLog {
    fn error(&mut self, message: impl std::fmt::Display) {
        let message = message.to_string();
        if self.last.as_deref() != Some(message.as_str()) {
            log(&message);
            self.last = Some(message);
        }
    }

    fn ok(&mut self, message: &str) {
        if self.last.take().is_some() {
            log(message);
        }
    }
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).clamp(Duration::from_secs(2), MAX_BACKOFF)
}

fn run(options: &Options) -> std::io::Result<i32> {
    if std::env::var_os("HERDR_PANE_ID").is_some() {
        log("run the bridge outside collie panes, for example as the systemd user unit; collie rejects orders from panes");
        return Ok(2);
    }
    let atlas = match connect(options) {
        Ok(atlas) => Arc::new(atlas),
        Err(code) => return Ok(code),
    };
    // Erst prüfen, ob der Token gilt; ein Netzfehler hält den Start nicht auf.
    let mut wait = DEFAULT_WAIT;
    match atlas.device() {
        Ok(device) => {
            wait = device
                .get("warteMax")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(DEFAULT_WAIT);
            log(format!(
                "paired as {} on {}, valid until {}, long poll {wait} s",
                str_field(&device, "/login"),
                str_field(&device, "/geraet/name"),
                str_field(&device, "/gueltigBis"),
            ));
        }
        Err(err @ AtlasError::Reauth(_)) => {
            log(&err);
            return Ok(EXIT_REAUTH);
        }
        Err(err) => log(format!("cannot check the device yet: {err}")),
    }
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        exit: AtomicI32::new(0),
    });
    if let Err(err) = ctrlc::set_handler({
        let shared = shared.clone();
        move || shared.stop_with(0)
    }) {
        log(format!("cannot install signal handler: {err}"));
    }
    let roots = options.roots();
    let stand = std::thread::spawn({
        let (atlas, shared) = (atlas.clone(), shared.clone());
        move || stand_loop(&atlas, &shared, &roots)
    });
    let master = options.master.clone();
    let orders = std::thread::spawn({
        let (atlas, shared) = (atlas.clone(), shared.clone());
        move || order_loop(&atlas, &shared, wait, master.as_deref())
    });
    let _ = stand.join();
    let _ = orders.join();
    Ok(shared.exit.load(Ordering::SeqCst))
}

/// Liest collie alle 3 s und schickt den Stand bei Änderung, sonst
/// spätestens alle 30 s einen Heartbeat.
fn stand_loop(atlas: &Atlas, shared: &Shared, roots: &[PathBuf]) {
    let mut sent: Option<String> = None;
    let mut last_contact: Option<Instant> = None;
    let mut backoff = Duration::ZERO;
    let mut collie_log = QuietLog::default();
    let mut atlas_log = QuietLog::default();
    while !shared.stopped() {
        let body = match read_snapshot() {
            Ok(snapshot) => {
                collie_log.ok("collie is reachable again");
                stand_body(build_stand(&snapshot, roots, read_form_file))
            }
            Err(err) => {
                // Ohne collie schweigt die Brücke, damit Atlas „offline“ zeigt.
                collie_log.error(err);
                shared.sleep(COLLIE_RETRY);
                continue;
            }
        };
        let changed = sent.as_deref() != Some(body.as_str());
        let due = last_contact.is_none_or(|at| at.elapsed() >= HEARTBEAT);
        if changed || due {
            let payload = if changed {
                body.clone()
            } else {
                heartbeat_body()
            };
            match atlas.push(&payload) {
                Ok(_) => {
                    atlas_log.ok("atlas accepts the stand again");
                    sent = Some(body);
                    last_contact = Some(Instant::now());
                    backoff = Duration::ZERO;
                }
                Err(err @ AtlasError::Reauth(_)) => {
                    log(&err);
                    shared.stop_with(EXIT_REAUTH);
                    return;
                }
                Err(AtlasError::Off) => {
                    atlas_log.error(AtlasError::Off);
                    shared.sleep(OFF_RETRY);
                    continue;
                }
                Err(err @ AtlasError::Rejected { .. }) => {
                    // Derselbe Stand würde wieder abgelehnt; erst eine
                    // Änderung schickt ihn neu.
                    atlas_log.error(format!("stand {err}"));
                    sent = Some(body);
                }
                Err(err @ AtlasError::Retry(_)) => {
                    atlas_log.error(format!("stand: {err}"));
                    backoff = next_backoff(backoff);
                    shared.sleep(backoff);
                    continue;
                }
            }
        }
        shared.sleep(DEFAULT_INTERVAL);
    }
}

/// Text, den der Master bekommt, oder der Grund für die Ablehnung.
fn order_text(order: &Order) -> Result<String, String> {
    let text = order.text.trim();
    if text.is_empty() {
        return Err("Auftrag ohne Text".into());
    }
    match order.art.as_str() {
        "auftrag" => Ok(text.to_owned()),
        "formular-antwort" => Ok(format!(
            "Antwort auf Formular {}:\n{text}",
            order.formular.as_deref().unwrap_or("?")
        )),
        other => Err(format!("unbekannte Art {other}")),
    }
}

/// Ergebnis einer Zustellung an collie.
enum Delivery {
    Ack(Ack),
    /// collie ist nicht erreichbar; Atlas stellt den Auftrag nach 60 s erneut.
    Later(String),
    /// Die Brücke darf keine Aufträge anlegen; anhalten.
    Forbidden(String),
}

fn deliver(order: &Order, master: Option<&str>) -> Delivery {
    let text = match order_text(order) {
        Ok(text) => text,
        Err(reason) => return Delivery::Ack(Ack::rejected(reason)),
    };
    let response = super::send_request(&Request {
        id: format!("cli:atlas:order:{}", order.id),
        method: Method::ChatOrder(ChatOrderParams {
            workspace_id: master.map(str::to_owned),
            order_id: order.id.to_string(),
            source: "atlas".into(),
            from: if order.von.is_empty() {
                "Atlas".into()
            } else {
                order.von.clone()
            },
            text,
        }),
    });
    let response = match response {
        Ok(response) => response,
        Err(err) => return Delivery::Later(format!("collie: {err}")),
    };
    let Some(error) = response.get("error") else {
        return Delivery::Ack(Ack::delivered());
    };
    let code = str_field(error, "/code");
    let message = str_field(error, "/message");
    match code {
        "chat_order_forbidden" => Delivery::Forbidden(message.to_owned()),
        // Ein älterer collie-Server kennt `chat.order` noch nicht. Ohne
        // Quittung stellt Atlas den Auftrag nach 60 s erneut, dann vielleicht
        // schon an den aktualisierten Server.
        "invalid_request" if message.contains("chat.order") => Delivery::Later(
            "the collie server does not know chat.order yet; update collie (herdr update) and restart its server".into(),
        ),
        "chat_no_master" => Delivery::Ack(Ack::rejected("kein Master Chat offen")),
        _ => Delivery::Ack(Ack::rejected(format!("{code}: {message}"))),
    }
}

/// Holt Aufträge per Long-Poll, stellt jede ID höchstens einmal zu und
/// quittiert Wiederholungen mit derselben Quittung.
fn order_loop(atlas: &Atlas, shared: &Shared, wait: u64, master: Option<&str>) {
    let mut handled: HashMap<u64, Ack> = HashMap::new();
    let mut backoff = Duration::ZERO;
    let mut atlas_log = QuietLog::default();
    let mut collie_log = QuietLog::default();
    while !shared.stopped() {
        // Ohne collie keine Polls, damit Atlas „offline“ zeigt.
        if let Err(err) = super::target::api_client().and_then(|client| {
            client
                .status_with_timeout(Duration::from_secs(2))
                .map_err(|err| std::io::Error::other(err.to_string()))
        }) {
            collie_log.error(format!("collie: {err}"));
            shared.sleep(COLLIE_RETRY);
            continue;
        }
        collie_log.ok("collie is reachable again");
        let orders = match atlas.orders(wait) {
            Ok(orders) => {
                atlas_log.ok("long poll works again");
                backoff = Duration::ZERO;
                orders
            }
            Err(err @ AtlasError::Reauth(_)) => {
                log(&err);
                shared.stop_with(EXIT_REAUTH);
                return;
            }
            Err(AtlasError::Off) => {
                atlas_log.error(AtlasError::Off);
                shared.sleep(OFF_RETRY);
                continue;
            }
            Err(err) => {
                atlas_log.error(format!("auftraege: {err}"));
                backoff = next_backoff(backoff);
                shared.sleep(backoff);
                continue;
            }
        };
        for order in orders {
            if shared.stopped() {
                return;
            }
            let ack = match handled.get(&order.id) {
                Some(ack) => ack.clone(),
                None => match deliver(&order, master) {
                    Delivery::Ack(ack) => {
                        log(format!("order {} {}", order.id, ack.status));
                        handled.insert(order.id, ack.clone());
                        ack
                    }
                    Delivery::Later(err) => {
                        log(format!("order {} waits: {err}", order.id));
                        continue;
                    }
                    Delivery::Forbidden(err) => {
                        log(format!("order {} refused by collie: {err}", order.id));
                        shared.stop_with(1);
                        return;
                    }
                },
            };
            match atlas.acknowledge(order.id, &ack) {
                Ok(()) => {}
                Err(err @ AtlasError::Reauth(_)) => {
                    log(&err);
                    shared.stop_with(EXIT_REAUTH);
                    return;
                }
                // 404 und 409: Atlas kennt den Auftrag nicht mehr oder hat
                // schon eine andere Quittung; nicht wiederholen.
                Err(err @ AtlasError::Rejected { .. }) => {
                    log(format!("quittung {}: {err}", order.id));
                }
                // Atlas liefert den Auftrag nach 60 s erneut, dann geht die
                // gemerkte Quittung noch einmal hinaus.
                Err(err) => log(format!("quittung {}: {err}", order.id)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn credentials() -> Credentials {
        Credentials {
            url: "https://atlas.example".into(),
            token: "atlas_collie_geheim".into(),
        }
    }

    #[test]
    fn env_file_parsing_handles_comments_export_and_quotes() {
        let values = parse_env_file(
            "# Token atlas-collie, Scope collie, 2026-12-03, läuft 2027-03-03 ab\n\
             export ATLAS_COLLIE_TOKEN=\"atlas_collie_abc\"\n\
             ATLAS_URL='https://atlas.example'\n\n",
        );
        assert_eq!(values["ATLAS_COLLIE_TOKEN"], "atlas_collie_abc");
        assert_eq!(values["ATLAS_URL"], "https://atlas.example");
    }

    #[test]
    fn credentials_debug_hides_the_token() {
        assert!(!format!("{:?}", credentials()).contains("geheim"));
    }

    #[test]
    fn plain_http_is_only_allowed_for_localhost() {
        assert!(allowed_url("https://atlas.pa.lit-systems.de"));
        assert!(allowed_url("http://localhost:3000"));
        assert!(!allowed_url("http://atlas.pa.lit-systems.de"));
    }

    #[test]
    fn curl_config_quotes_the_body_and_keeps_the_token_out_of_args() {
        let body = r#"{"text":"a \"b\"\nc\\d"}"#;
        let config = curl_config(
            &credentials(),
            "POST",
            "/api/collie/stand",
            Some(body),
            Duration::from_secs(30),
        );
        assert!(config.contains("url = \"https://atlas.example/api/collie/stand\"\n"));
        assert!(config.contains("header = \"Authorization: Bearer atlas_collie_geheim\"\n"));
        assert!(config.contains(r#"data-binary = "{\"text\":\"a \\\"b\\\"\\nc\\\\d\"}""#));
        assert!(config.contains("write-out = \"\\n%{http_code}\"\n"));
        // Jede Einstellung steht auf genau einer Zeile.
        assert_eq!(
            config
                .lines()
                .filter(|l| l.starts_with("data-binary"))
                .count(),
            1
        );
    }

    #[test]
    fn classify_maps_status_codes_to_bridge_actions() {
        let response = |status, body: &str| HttpResponse {
            status,
            body: body.into(),
        };
        assert_eq!(
            classify(response(200, r#"{"ok":true}"#)).unwrap()["ok"],
            true
        );
        assert_eq!(
            classify(response(401, r#"{"error":"x","code":"token_abgelaufen"}"#)),
            Err(AtlasError::Reauth("token_abgelaufen".into()))
        );
        assert_eq!(
            classify(response(403, r#"{"error":"x","code":"collie_aus"}"#)),
            Err(AtlasError::Off)
        );
        assert!(matches!(
            classify(response(413, r#"{"error":"zu groß","code":"zu_gross"}"#)),
            Err(AtlasError::Rejected { status: 413, .. })
        ));
        assert!(matches!(
            classify(response(503, "")),
            Err(AtlasError::Retry(_))
        ));
    }

    #[test]
    fn parse_form_reads_questions_options_and_skips_answers() {
        let questions = parse_form(
            "# Freigaben\n\n\
             ## F1. Soll ich mergen?\n\n\
             **Worum es geht:** PR #4.\n\n\
             - [ ] ja (empfohlen): merge\n\
             - [x] nein\n\n\
             > \n\n\
             ## F2. Token anlegen\n\n\
             - [ ] erledigt\n\n\
             > schon passiert\n",
        );
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].id, "q1");
        assert_eq!(
            questions[0].text,
            "Soll ich mergen?\n\n**Worum es geht:** PR #4."
        );
        assert_eq!(questions[0].optionen, ["ja (empfohlen): merge", "nein"]);
        assert_eq!(questions[1].id, "q2");
        assert_eq!(questions[1].optionen, ["erledigt"]);
        assert!(!questions[1].text.contains("schon passiert"));
    }

    #[test]
    fn parse_form_without_sections_is_one_question() {
        let questions = parse_form("Bitte prüfen:\n- [ ] ok\n");
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].text, "Bitte prüfen:");
        assert_eq!(questions[0].optionen, ["ok"]);
    }

    #[test]
    fn issue_link_takes_the_first_issue_url() {
        assert_eq!(
            issue_link("Ticket: https://git.pa.lit-systems.de/devops/atlas/issues/108 – lies es, dazu https://x/issues/1").as_deref(),
            Some("https://git.pa.lit-systems.de/devops/atlas/issues/108")
        );
        assert_eq!(issue_link("kein Ticket"), None);
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            workspaces: vec![
                json!({"workspace_id": "w1", "label": "Master Chat", "agent_status": "idle",
                       "team": {"role": "master"}}),
                json!({"workspace_id": "w2", "label": "Brücke", "agent_status": "working",
                       "working_since": 1_796_000_000_000u64,
                       "worktree": {"repo_root": "/home/u/git/collie-work"},
                       "team": {"role": "child", "parent_workspace_id": "w1",
                                "assignment": "Ticket https://git.example/devops/atlas/issues/108"}}),
                json!({"workspace_id": "w3", "label": "privat", "agent_status": "blocked",
                       "team": {"role": "child", "parent_workspace_id": "w1"}}),
                json!({"workspace_id": "w4", "label": "gestoppt", "agent_status": "unknown",
                       "stopped_agent": "claude",
                       "team": {"role": "child", "parent_workspace_id": "w1"}}),
            ],
            panes: vec![
                json!({"workspace_id": "w1", "cwd": "/home/u/git"}),
                json!({"workspace_id": "w3", "cwd": "/home/u/projects/private/collie"}),
                json!({"workspace_id": "w4", "cwd": "/home/u/git/forgejo/devops/x"}),
            ],
            user_inbox: vec![
                json!({"id": 1, "at": 1_796_000_000_000u64, "kind": "nachricht", "important": true,
                       "title": "Fertig", "text": "Alles grün", "read": false, "finished": false,
                       "workspace_id": "w1", "chat": "Master Chat", "master": true}),
                json!({"id": 2, "at": 1_796_000_100_000u64, "kind": "formular", "important": true,
                       "title": "Freigabe", "text": "", "path": "/tmp/form.md", "read": true,
                       "finished": false, "workspace_id": "w1"}),
                json!({"id": 3, "at": 1_796_000_200_000u64, "kind": "wizard", "important": false,
                       "title": "Token anlegen", "text": "geheimer Ablauf", "path": "/tmp/w.sh",
                       "read": false, "finished": false, "workspace_id": "w1"}),
                json!({"id": 4, "at": 1_796_000_300_000u64, "kind": "formular", "important": true,
                       "title": "alt", "finished": true, "workspace_id": "w1"}),
                json!({"id": 5, "at": 1_796_000_400_000u64, "kind": "nachricht", "important": true,
                       "title": "privat", "text": "nicht senden", "workspace_id": "w3"}),
            ],
        }
    }

    #[test]
    fn build_stand_keeps_only_work_chats_and_hides_paths() {
        let roots = vec![PathBuf::from("/home/u/git")];
        let stand = build_stand(&snapshot(), &roots, |path| {
            (path == "/tmp/form.md")
                .then(|| "## F1. Mergen?\n- [ ] ja\n- [ ] nein\n> \n".to_owned())
        });

        let children = stand
            .children
            .iter()
            .map(|child| (child.id.as_str(), child.status.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(children, [("w2", "arbeitet"), ("w4", "gestoppt")]);
        assert_eq!(
            stand.children[0].issue.as_deref(),
            Some("https://git.example/devops/atlas/issues/108")
        );
        assert_eq!(
            stand.children[0].seit.as_deref(),
            Some("2026-11-30T00:53:20Z")
        );

        let inbox = stand
            .inbox
            .iter()
            .map(|entry| (entry.id.as_str(), entry.art.as_str(), entry.text.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            inbox,
            [
                ("w1-3", "wizard", None),
                ("w1-2", "formular", None),
                ("w1-1", "nachricht", Some("Alles grün")),
            ]
        );
        assert_eq!(stand.formulare.len(), 1);
        assert_eq!(stand.formulare[0].id, "w1-2");
        assert_eq!(stand.formulare[0].fragen[0].optionen, ["ja", "nein"]);

        let json = stand_body(stand);
        assert!(!json.contains("/tmp/"), "{json}");
        assert!(!json.contains("geheimer Ablauf"), "{json}");
        assert!(!json.contains("nicht senden"), "{json}");
    }

    #[test]
    fn stand_body_stays_under_the_atlas_limit() {
        let mut stand = build_stand(&snapshot(), &[PathBuf::from("/home/u/git")], |_| None);
        let entry = stand.inbox[2].clone();
        stand.inbox = (0..MAX_INBOX)
            .map(|index| StandInboxEntry {
                id: format!("w1-{index}"),
                text: Some("x".repeat(MAX_INBOX_TEXT)),
                ..entry.clone()
            })
            .collect();
        let json = stand_body(stand);
        assert!(json.len() <= MAX_BODY);
        assert!(json.contains("\"inbox\""));
    }

    #[test]
    fn order_text_formats_orders_and_form_answers() {
        let order = |art: &str, text: &str| Order {
            id: 12,
            art: art.into(),
            text: text.into(),
            von: "Marcel.Maier".into(),
            formular: Some("w1-2".into()),
        };
        assert_eq!(
            order_text(&order("auftrag", " Bitte #109 ")).unwrap(),
            "Bitte #109"
        );
        assert_eq!(
            order_text(&order("formular-antwort", "q1: ja")).unwrap(),
            "Antwort auf Formular w1-2:\nq1: ja"
        );
        assert!(order_text(&order("loeschen", "x")).is_err());
        assert!(order_text(&order("auftrag", "  ")).is_err());
    }

    #[test]
    fn truncate_marks_the_cut() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
        assert_eq!(truncate("äöüß", 4), "äöüß");
    }

    #[test]
    fn options_parse_roots_and_wait() {
        let options = Options::parse(&[
            "--root".into(),
            "/a".into(),
            "--root".into(),
            "/b".into(),
            "--warte".into(),
            "25".into(),
        ])
        .unwrap();
        assert_eq!(options.roots(), [PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(options.wait, Some(25));
        assert!(Options::parse(&["--warte".into(), "x".into()]).is_err());
    }
}
