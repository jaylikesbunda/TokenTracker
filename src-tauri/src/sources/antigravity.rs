//! Google Antigravity usage parsing.
//!
//! Current Antigravity builds store every conversation as a SQLite database in
//! `~/.gemini/<app>/conversations/<cascade-id>.db` (plus WAL sidecars while the
//! app is running). Completed model generations live in `gen_metadata.data` as
//! protobuf blobs; `steps.metadata` carries the generation timestamps. The
//! sibling `conversation_summaries.db` is Antigravity's session index and
//! supplies titles and workspace URIs when available.
//!
//! Older `.pb` conversations use a different protobuf container and are not
//! decoded here; current `.db` sessions are indexed directly offline.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use crate::cache::FileCache;
use crate::pricing;
use crate::sources::{home_dir, AGENT_ANTIGRAVITY};

use super::UsageRecord;

pub struct Source {
    pub records: Vec<UsageRecord>,
}

#[derive(Clone)]
struct ConversationRoot {
    app_root: PathBuf,
    conversations: PathBuf,
}

fn conversation_roots(home: &Path) -> Vec<ConversationRoot> {
    ["antigravity", "antigravity-cli", "antigravity-ide"]
        .iter()
        .flat_map(|app| {
            let app_root = home.join(".gemini").join(app);
            [
                ConversationRoot {
                    app_root: app_root.clone(),
                    conversations: app_root.join("conversations"),
                },
                ConversationRoot {
                    app_root: app_root.clone(),
                    conversations: app_root.join("implicit"),
                },
            ]
        })
        .collect()
}

pub fn scan(cache: &mut FileCache, errors: &mut Vec<String>) -> Source {
    let Some(home) = home_dir() else {
        return Source { records: vec![] };
    };
    let roots = conversation_roots(&home);

    // The session index is small, but it changes independently of individual
    // conversation DBs when titles are generated. Merge all app variants by
    // conversation id and fill missing fields rather than preferring one app.
    let mut index: HashMap<String, IndexMeta> = HashMap::new();
    let mut loaded_indexes: HashSet<PathBuf> = HashSet::new();
    for root in &roots {
        let summary_db = root.app_root.join("conversation_summaries.db");
        if !summary_db.is_file() || !loaded_indexes.insert(summary_db.clone()) {
            continue;
        }
        match read_summary_index(&summary_db) {
            Ok(found) => merge_index(&mut index, found),
            Err(e) => errors.push(format!(
                "Antigravity: cannot read {}: {}",
                summary_db.display(),
                e
            )),
        }
    }

    // Antigravity migrations can leave the same cascade copied under both the
    // app and IDE roots. Pick the newest copy of each cascade so duplicated
    // installations do not double-count usage.
    let mut candidates: HashMap<String, (PathBuf, PathBuf, SystemTime)> = HashMap::new();
    for root in &roots {
        let Ok(rd) = std::fs::read_dir(&root.conversations) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() || !path.extension().map(|e| e == "db").unwrap_or(false) {
                continue;
            }
            let session_id = path
                .file_stem()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if session_id.is_empty() {
                continue;
            }
            let (mtime, _) = fingerprint(&path);
            match candidates.get(&session_id) {
                Some((_, _, prev)) if *prev >= mtime => {}
                _ => {
                    candidates.insert(session_id, (path, root.app_root.clone(), mtime));
                }
            }
        }
    }

    if candidates.is_empty() {
        return Source { records: vec![] };
    }

    let mut all: Vec<UsageRecord> = Vec::new();
    let mut sorted: Vec<_> = candidates.into_iter().collect();
    sorted.sort_by(|(a, _), (b, _)| a.cmp(b));

    for (session_id, (path, app_root, _)) in sorted {
        let meta = index.get(&session_id).cloned();
        let (mtime, size) = combined_fingerprint(&path, meta.as_ref());
        let records = match cache.get(&path, mtime, size) {
            Some(records) => records,
            None => {
                let records = match read_conversation_db(&path, &app_root, meta.as_ref()) {
                    Ok(records) => records,
                    Err(e) => {
                        errors.push(format!(
                            "Antigravity: cannot read {}: {}",
                            path.display(),
                            e
                        ));
                        vec![]
                    }
                };
                cache.insert(path.clone(), mtime, size, records.clone());
                records
            }
        };
        all.extend(records);
    }

    if all.is_empty() {
        errors.push("Antigravity: no usage data found in .db sessions".into());
    }

    Source { records: all }
}

// ---------------------------------------------------------------------------
// session index (`conversation_summaries.db`)
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
struct IndexMeta {
    title: String,
    cwd: String,
    last_modified: i64,
}

fn merge_index(target: &mut HashMap<String, IndexMeta>, found: HashMap<String, IndexMeta>) {
    for (id, meta) in found {
        target
            .entry(id)
            .and_modify(|old| {
                if old.title.is_empty() && !meta.title.is_empty() {
                    old.title = meta.title.clone();
                }
                if old.cwd.is_empty() && !meta.cwd.is_empty() {
                    old.cwd = meta.cwd.clone();
                }
                old.last_modified = old.last_modified.max(meta.last_modified);
            })
            .or_insert(meta);
    }
}

fn open_sqlite(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(conn) => conn,
        // Read-only WAL access can fail when the shm sidecar was cleaned up.
        // Opening normally still performs no writes and lets SQLite recover it.
        Err(_) => Connection::open(path).map_err(|e| e.to_string())?,
    };
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn read_summary_index(path: &Path) -> Result<HashMap<String, IndexMeta>, String> {
    let conn = open_sqlite(path)?;
    let mut stmt = conn
        .prepare(
            "SELECT conversation_id, title, workspace_uris, last_modified_time \
             FROM conversation_summaries",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut out = HashMap::new();
    for row in rows {
        let Ok((id, title, workspace_uris, modified)) = row else {
            continue;
        };
        let cwd = workspace_uris
            .as_deref()
            .map(first_workspace_path)
            .unwrap_or_default();
        out.insert(
            id,
            IndexMeta {
                title: title.unwrap_or_default(),
                cwd,
                last_modified: modified.as_deref().map(parse_index_datetime).unwrap_or(0),
            },
        );
    }
    Ok(out)
}

fn parse_index_datetime(raw: &str) -> i64 {
    let normalized = raw.replacen(' ', "T", 1);
    DateTime::parse_from_rfc3339(&normalized)
        .map(|d| d.timestamp())
        .unwrap_or(0)
}

fn first_workspace_path(raw: &str) -> String {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return String::new();
    };
    value
        .as_array()
        .and_then(|items| items.iter().find_map(|v| v.as_str()))
        .map(file_uri_to_path)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// protobuf decoding (only the fields TokenTracker needs)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ProtoField {
    number: u32,
    wire_type: u32,
    value: u64,
    bytes: Vec<u8>,
}

fn read_varint(data: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    while offset < data.len() {
        let byte = data[offset];
        offset += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((value, offset));
        }
        shift += 7;
        if shift > 70 {
            return None;
        }
    }
    None
}

fn parse_proto_fields(data: &[u8]) -> Vec<ProtoField> {
    let mut fields = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let Some((key, next)) = read_varint(data, offset) else {
            break;
        };
        offset = next;
        let number = (key >> 3) as u32;
        let wire_type = (key & 7) as u32;
        if number == 0 {
            break;
        }
        match wire_type {
            0 => {
                let Some((value, next)) = read_varint(data, offset) else {
                    break;
                };
                fields.push(ProtoField {
                    number,
                    wire_type,
                    value,
                    bytes: Vec::new(),
                });
                offset = next;
            }
            1 => {
                if offset + 8 > data.len() {
                    break;
                }
                fields.push(ProtoField {
                    number,
                    wire_type,
                    value: 0,
                    bytes: data[offset..offset + 8].to_vec(),
                });
                offset += 8;
            }
            2 => {
                let Some((len, next)) = read_varint(data, offset) else {
                    break;
                };
                offset = next;
                let Ok(len) = usize::try_from(len) else { break };
                if offset + len > data.len() {
                    break;
                }
                fields.push(ProtoField {
                    number,
                    wire_type,
                    value: 0,
                    bytes: data[offset..offset + len].to_vec(),
                });
                offset += len;
            }
            5 => {
                if offset + 4 > data.len() {
                    break;
                }
                fields.push(ProtoField {
                    number,
                    wire_type,
                    value: 0,
                    bytes: data[offset..offset + 4].to_vec(),
                });
                offset += 4;
            }
            _ => break,
        }
    }
    fields
}

fn first_field(fields: &[ProtoField], number: u32) -> Option<&ProtoField> {
    fields.iter().find(|f| f.number == number)
}

fn field_text(field: Option<&ProtoField>) -> Option<String> {
    let bytes = &field?.bytes;
    if bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8(bytes.clone()).ok()?;
    if text.is_empty()
        || text
            .chars()
            .any(|c| (c.is_control() && c != '\n' && c != '\r' && c != '\t') || c == '\u{7f}')
    {
        return None;
    }
    Some(text)
}

fn field_u64(field: Option<&ProtoField>) -> u64 {
    match field {
        Some(f) if f.wire_type == 0 => f.value,
        _ => 0,
    }
}

fn metadata_attributes(chat_fields: &[ProtoField]) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    for field in chat_fields.iter().filter(|f| f.number == 20) {
        let pair = parse_proto_fields(&field.bytes);
        let key = field_text(first_field(&pair, 1));
        let value = field_text(first_field(&pair, 2));
        if let (Some(key), Some(value)) = (key, value) {
            attrs.insert(key, value);
        }
    }
    attrs
}

fn proto_timestamp(field: Option<&ProtoField>) -> i64 {
    let Some(field) = field else { return 0 };
    if let Some(text) = field_text(Some(field)) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&text) {
            return dt.timestamp();
        }
    }
    if !field.bytes.is_empty() {
        let nested = parse_proto_fields(&field.bytes);
        let seconds = field_u64(first_field(&nested, 1));
        if seconds > 0 {
            return seconds as i64;
        }
    }
    if field.wire_type == 0 && field.value > 0 {
        // Accept either seconds or milliseconds.
        return if field.value < 1_000_000_000_000 {
            field.value as i64
        } else {
            (field.value / 1000) as i64
        };
    }
    0
}

fn chat_created_at(chat_fields: &[ProtoField]) -> i64 {
    first_field(chat_fields, 9)
        .map(|f| parse_proto_fields(&f.bytes))
        .map(|metadata| proto_timestamp(first_field(&metadata, 4)))
        .unwrap_or(0)
}

fn decode_packed_varints(data: &[u8]) -> Vec<u64> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let Some((value, next)) = read_varint(data, offset) else {
            break;
        };
        out.push(value);
        offset = next;
    }
    out
}

// ---------------------------------------------------------------------------
// model names / pricing ids
// ---------------------------------------------------------------------------

fn display_model_id(display: &str) -> String {
    let lower = display.to_lowercase();
    if lower.contains("gemini 4 neon") {
        "gemini-4-neon".into()
    } else if lower.contains("gemini 4 hydrogen") {
        "gemini-4-hydrogen".into()
    } else if lower.contains("gemini 3.5 flash") {
        "gemini-3.5-flash".into()
    } else if lower.contains("gemini 3.1 pro") {
        "gemini-3.1-pro-preview".into()
    } else if lower.contains("gemini 3.1 flash lite") {
        "gemini-3.1-flash-lite".into()
    } else if lower.contains("gemini 3.1 flash") {
        "gemini-3.1-flash".into()
    } else if lower.contains("gemini 3 flash") {
        "gemini-3-flash-preview".into()
    } else if lower.contains("gemini 3 pro") {
        "gemini-3-pro-preview".into()
    } else if lower.contains("claude sonnet 4.6") {
        "claude-sonnet-4-6".into()
    } else if lower.contains("claude opus 4.6") {
        "claude-opus-4-6".into()
    } else if lower.contains("claude opus 5.5") {
        "claude-opus-5-5".into()
    } else {
        String::new()
    }
}

fn placeholder_model_id(placeholder: &str) -> String {
    match placeholder {
        // Corroborated by Antigravity's model catalog and gen_metadata display
        // names. These are best-effort because placeholders are catalog entries
        // rather than stable public API ids.
        "MODEL_PLACEHOLDER_M16" | "MODEL_PLACEHOLDER_M37" | "MODEL_PLACEHOLDER_M36" => {
            "gemini-3.1-pro-preview".into()
        }
        "MODEL_PLACEHOLDER_M84" => "gemini-3.5-flash".into(),
        "MODEL_PLACEHOLDER_M18" => "gemini-3-flash-preview".into(),
        "MODEL_PLACEHOLDER_M20" | "MODEL_PLACEHOLDER_M132" => "gemini-3.5-flash".into(),
        "MODEL_PLACEHOLDER_M35" => "claude-sonnet-4-6".into(),
        "MODEL_PLACEHOLDER_M26" => "claude-opus-4-6".into(),
        "MODEL_PLACEHOLDER_M401" => "claude-opus-5-5".into(),
        "MODEL_PLACEHOLDER_M527" | "MODEL_PLACEHOLDER_M528" | "MODEL_PLACEHOLDER_M530" => {
            "gemini-4-hydrogen".into()
        }
        "MODEL_PLACEHOLDER_M532"
        | "MODEL_PLACEHOLDER_M533"
        | "MODEL_PLACEHOLDER_M534"
        | "MODEL_PLACEHOLDER_M535" => "gemini-4-neon".into(),
        _ => String::new(),
    }
}

fn strip_quality_suffix(model: &str) -> &str {
    let mut out = model;
    for suffix in ["-xhigh", "-high", "-medium", "-low", "-agent", "-thinking"] {
        if let Some(stripped) = out.strip_suffix(suffix) {
            out = stripped;
            break;
        }
    }
    out.strip_suffix("-tiered").unwrap_or(out)
}

fn normalize_model_id(model: &str) -> String {
    let stripped = strip_quality_suffix(model.trim());
    match stripped {
        "gemini-pro" | "gemini-3.1-pro" => "gemini-3.1-pro-preview".into(),
        "gemini-3-pro" => "gemini-3-pro-preview".into(),
        "gemini-3-flash" | "gemini-3-flash-a" | "gemini-3-flash-d" => {
            "gemini-3-flash-preview".into()
        }
        other if other.starts_with("MODEL_PLACEHOLDER_") => String::new(),
        other => other.into(),
    }
}

fn antigravity_model(chat_fields: &[ProtoField]) -> String {
    let attrs = metadata_attributes(chat_fields);
    let raw = field_text(first_field(chat_fields, 19)).unwrap_or_default();
    let display = field_text(first_field(chat_fields, 21)).unwrap_or_default();

    let from_display = display_model_id(&display);
    if !from_display.is_empty() {
        return from_display;
    }
    let normalized = normalize_model_id(&raw);
    if !normalized.is_empty() {
        return normalized;
    }
    let from_placeholder = attrs
        .get("model_enum")
        .map(|m| placeholder_model_id(m))
        .unwrap_or_default();
    if !from_placeholder.is_empty() {
        return from_placeholder;
    }
    if !display.is_empty() {
        return display;
    }
    "unknown".into()
}

// ---------------------------------------------------------------------------
// conversation db parsing
// ---------------------------------------------------------------------------

fn read_conversation_db(
    path: &Path,
    app_root: &Path,
    index: Option<&IndexMeta>,
) -> Result<Vec<UsageRecord>, String> {
    let conn = open_sqlite(path)?;
    let session_id = path
        .file_stem()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let path_str = path.to_string_lossy().to_string();

    let generation_rows = {
        let mut stmt = conn
            .prepare("SELECT idx, data FROM gen_metadata ORDER BY idx")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(row) = row {
                out.push(row);
            }
        }
        out
    };
    if generation_rows.is_empty() {
        return Ok(vec![]);
    }

    let mut step_metadata: HashMap<i64, Vec<u8>> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT idx, metadata FROM steps ORDER BY idx") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        }) {
            for row in rows.flatten() {
                if let Some(metadata) = row.1 {
                    step_metadata.insert(row.0, metadata);
                }
            }
        }
    }

    let title = index
        .map(|m| m.title.clone())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| extract_prompt_title(&conn, &session_id, app_root));
    let cwd = index
        .map(|m| m.cwd.clone())
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| extract_workspace_path(&conn));
    let file_ts = file_mtime_secs(path);
    let index_ts = index.map(|m| m.last_modified).unwrap_or(0);

    let mut records = Vec::new();
    let mut seen_response_ids: HashSet<String> = HashSet::new();

    for (idx, data) in generation_rows {
        let root = parse_proto_fields(&data);
        let Some(chat_field) = first_field(&root, 1) else {
            continue;
        };
        let chat = parse_proto_fields(&chat_field.bytes);
        let Some(usage_field) = first_field(&chat, 4) else {
            continue;
        };
        let usage = parse_proto_fields(&usage_field.bytes);
        if usage.is_empty() {
            continue;
        }

        // exa.codeium_common_pb.ModelUsageStats: 2 input (uncached), 3 output
        // total, 4 cache write, 5 cache read, 9 thinking output, 10 response
        // output, 11 response id. Field 3 is the authoritative output total;
        // the split exists for older rows where the total was omitted.
        let input = field_u64(first_field(&usage, 2));
        let output = if first_field(&usage, 3).is_some() {
            field_u64(first_field(&usage, 3))
        } else {
            field_u64(first_field(&usage, 9)).saturating_add(field_u64(first_field(&usage, 10)))
        };
        let cache_creation = field_u64(first_field(&usage, 4));
        let cache_read = field_u64(first_field(&usage, 5));
        if input == 0 && output == 0 {
            continue;
        }

        let response_id = field_text(first_field(&usage, 11)).unwrap_or_else(|| idx.to_string());
        if !seen_response_ids.insert(response_id) {
            continue;
        }

        let mut step_indices = Vec::new();
        for field in root.iter().filter(|f| f.number == 2) {
            if field.wire_type == 2 {
                step_indices.extend(decode_packed_varints(&field.bytes));
            } else if field.wire_type == 0 {
                step_indices.push(field.value);
            }
        }
        let first_step_ts = step_indices
            .first()
            .and_then(|idx| step_metadata.get(&(*idx as i64)))
            .map(|metadata| proto_timestamp(first_field(&parse_proto_fields(metadata), 1)))
            .unwrap_or(0);

        let created_ts = chat_created_at(&chat);
        let ts = if created_ts > 0 {
            created_ts
        } else if first_step_ts > 0 {
            first_step_ts
        } else if file_ts > 0 {
            file_ts
        } else {
            index_ts
        };

        let model = antigravity_model(&chat);
        let cost = pricing::cost(&model, input, output, cache_creation, cache_read);
        records.push(UsageRecord {
            agent: AGENT_ANTIGRAVITY,
            model,
            ts,
            input,
            output,
            cache_creation,
            cache_read,
            cost,
            session_id: session_id.clone(),
            title: title.clone(),
            cwd: cwd.clone(),
            path: path_str.clone(),
        });
    }

    records.sort_by_key(|r| r.ts);
    Ok(records)
}

fn file_mtime_secs(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn extract_prompt_title(conn: &Connection, session_id: &str, app_root: &Path) -> String {
    let transcript = extract_transcript_prompt(session_id, app_root);
    if !transcript.is_empty() {
        return transcript;
    }
    extract_sqlite_prompt(conn)
}

fn clean_user_prompt(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let start = lower
        .find("<user_request>")
        .map(|i| i + "<user_request>".len())
        .unwrap_or(0);
    let end = lower[start..]
        .find("</user_request>")
        .map(|i| start + i)
        .unwrap_or(raw.len());
    raw.get(start..end)
        .unwrap_or(raw)
        .trim()
        .chars()
        .take(500)
        .collect()
}

fn prompt_content_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => clean_user_prompt(s),
        serde_json::Value::Array(items) => {
            for item in items {
                let text = match item {
                    serde_json::Value::String(s) => clean_user_prompt(s),
                    serde_json::Value::Object(_) => item
                        .get("text")
                        .and_then(|t| t.as_str())
                        .map(clean_user_prompt)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                if !text.is_empty() {
                    return text;
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn extract_transcript_prompt(session_id: &str, app_root: &Path) -> String {
    let path = app_root
        .join("brain")
        .join(session_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let Ok(file) = File::open(path) else {
        return String::new();
    };
    for line in BufReader::new(file).lines().take(50).flatten() {
        if !line.contains("\"USER_INPUT\"") {
            continue;
        }
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if json.get("type").and_then(|v| v.as_str()) != Some("USER_INPUT") {
            continue;
        }
        let text = json
            .get("content")
            .map(prompt_content_text)
            .unwrap_or_default();
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

fn extract_sqlite_prompt(conn: &Connection) -> String {
    let blob: Option<Vec<u8>> = conn
        .query_row(
            "SELECT step_payload FROM steps WHERE idx = 0 OR step_type = 14 ORDER BY idx LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(blob) = blob else {
        return String::new();
    };
    let root = parse_proto_fields(&blob);
    let Some(tag19) = first_field(&root, 19) else {
        return String::new();
    };
    let sub = parse_proto_fields(&tag19.bytes);
    field_text(first_field(&sub, 2))
        .map(|s| clean_user_prompt(&s))
        .unwrap_or_default()
}

fn extract_workspace_path(conn: &Connection) -> String {
    let blobs: Vec<Vec<u8>> = (|| {
        let mut stmt = conn
            .prepare("SELECT data FROM trajectory_metadata_blob")
            .ok()?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0)).ok()?;
        Some(rows.flatten().collect())
    })()
    .unwrap_or_default();
    for blob in blobs {
        if let Some(path) = extract_file_uri_from_bytes(&blob) {
            return path;
        }
    }
    String::new()
}

fn extract_file_uri_from_bytes(bytes: &[u8]) -> Option<String> {
    const NEEDLE: &[u8] = b"file:///";
    let start = bytes
        .windows(NEEDLE.len())
        .position(|w| w.eq_ignore_ascii_case(NEEDLE))?;
    let tail = &bytes[start..];
    let end = tail
        .iter()
        .position(|b| *b <= 0x20 || *b == 0x7f || *b == b'"' || *b == b'\'')
        .unwrap_or(tail.len());
    let uri = String::from_utf8_lossy(&tail[..end]).to_string();
    let path = file_uri_to_path(&uri);
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

fn file_uri_to_path(uri: &str) -> String {
    if !uri.to_ascii_lowercase().starts_with("file://") {
        return String::new();
    }
    let rest = &uri[7..];
    let decoded = percent_decode(rest.as_bytes());
    if decoded.len() >= 4 {
        let bytes = decoded.as_bytes();
        if bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && bytes[3] == b'/'
        {
            let drive = (bytes[1] as char).to_ascii_uppercase();
            return format!("{}:{}", drive, &decoded[3..]).replace('/', "\\");
        }
    }
    decoded
}

fn percent_decode(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

// ---------------------------------------------------------------------------
// incremental-scan fingerprints
// ---------------------------------------------------------------------------

fn fingerprint(path: &Path) -> (SystemTime, u64) {
    let mut newest = UNIX_EPOCH;
    let mut size = 0u64;
    let mut paths = vec![path.to_path_buf()];
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    paths.push(PathBuf::from(wal));
    for p in paths {
        let Ok(meta) = std::fs::metadata(p) else {
            continue;
        };
        size = size.saturating_add(meta.len());
        if let Ok(mtime) = meta.modified() {
            if mtime > newest {
                newest = mtime;
            }
        }
    }
    (newest, size)
}

fn combined_fingerprint(path: &Path, index: Option<&IndexMeta>) -> (SystemTime, u64) {
    let (newest, mut size) = fingerprint(path);
    if let Some(meta) = index {
        size = size.saturating_add(index_meta_fingerprint(meta));
    }
    (newest, size)
}

fn index_meta_fingerprint(meta: &IndexMeta) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    mix(&meta.last_modified.to_le_bytes());
    mix(&(meta.title.len() as u64).to_le_bytes());
    mix(meta.title.as_bytes());
    mix(&(meta.cwd.len() as u64).to_le_bytes());
    mix(meta.cwd.as_bytes());
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn varint(mut value: u64, out: &mut Vec<u8>) {
        while value > 0x7f {
            out.push(((value & 0x7f) as u8) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn tag(field: u64, wire: u64, out: &mut Vec<u8>) {
        varint(field * 8 + wire, out);
    }

    fn bytes_field(field: u64, bytes: &[u8], out: &mut Vec<u8>) {
        tag(field, 2, out);
        varint(bytes.len() as u64, out);
        out.extend_from_slice(bytes);
    }

    fn string_field(field: u64, value: &str, out: &mut Vec<u8>) {
        bytes_field(field, value.as_bytes(), out);
    }

    fn varint_field(field: u64, value: u64, out: &mut Vec<u8>) {
        tag(field, 0, out);
        varint(value, out);
    }

    fn timestamp_field(field: u64, seconds: u64, out: &mut Vec<u8>) {
        let mut ts = Vec::new();
        varint_field(1, seconds, &mut ts);
        bytes_field(field, &ts, out);
    }

    fn attr(key: &str, value: &str) -> Vec<u8> {
        let mut out = Vec::new();
        string_field(1, key, &mut out);
        string_field(2, value, &mut out);
        out
    }

    fn create_test_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx integer, data blob, PRIMARY KEY(idx));
             CREATE TABLE steps (idx integer, step_type integer, metadata blob, step_payload blob, PRIMARY KEY(idx));
             CREATE TABLE trajectory_metadata_blob (id text, data blob, PRIMARY KEY(id));",
        )
        .unwrap();

        let mut usage = Vec::new();
        varint_field(2, 1000, &mut usage);
        varint_field(3, 220, &mut usage);
        varint_field(4, 30, &mut usage);
        varint_field(5, 400, &mut usage);
        varint_field(9, 170, &mut usage);
        varint_field(10, 50, &mut usage);
        string_field(11, "response-1", &mut usage);

        let mut chat = Vec::new();
        bytes_field(4, &usage, &mut chat);
        string_field(19, "gemini-4-neon", &mut chat);
        bytes_field(20, &attr("model_enum", "MODEL_PLACEHOLDER_M532"), &mut chat);
        string_field(21, "Gemini 4 Neon (High)", &mut chat);

        let mut generation = Vec::new();
        bytes_field(1, &chat, &mut generation);
        let mut packed = Vec::new();
        varint(0, &mut packed);
        bytes_field(2, &packed, &mut generation);

        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            params![generation],
        )
        .unwrap();

        let mut step_metadata = Vec::new();
        timestamp_field(1, 1_795_708_291, &mut step_metadata);
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata) VALUES (0, 101, ?1)",
            params![step_metadata],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
            params![b"\x0a\x13file:///i%3A/GTA6".to_vec()],
        )
        .unwrap();
    }

    #[test]
    fn parses_sqlite_generation_usage() {
        let dir = std::env::temp_dir().join(format!("tt-agy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cascade-1.db");
        create_test_db(&db);

        let records = read_conversation_db(&db, &dir, None).unwrap();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r.model, "gemini-4-neon");
        assert_eq!(r.input, 1000);
        assert_eq!(r.output, 220);
        assert_eq!(r.cache_creation, 30);
        assert_eq!(r.cache_read, 400);
        assert_eq!(r.ts, 1_795_708_291);
        assert_eq!(r.session_id, "cascade-1");
        assert_eq!(r.cwd, "I:\\GTA6");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uses_index_title_and_workspace() {
        let dir = std::env::temp_dir().join(format!("tt-agy-meta-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("cascade-2.db");
        create_test_db(&db);
        let meta = IndexMeta {
            title: "Indexed title".into(),
            cwd: "I:/workspace".into(),
            last_modified: 1_795_708_300,
        };
        let records = read_conversation_db(&db, &dir, Some(&meta)).unwrap();
        assert_eq!(records[0].title, "Indexed title");
        assert_eq!(records[0].cwd, "I:/workspace");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_internal_model_ids() {
        assert_eq!(
            normalize_model_id("gemini-4-hydrogen-tiered-high"),
            "gemini-4-hydrogen"
        );
        assert_eq!(
            normalize_model_id("claude-opus-5-5-medium"),
            "claude-opus-5-5"
        );
        assert_eq!(
            normalize_model_id("gemini-3-flash-a"),
            "gemini-3-flash-preview"
        );
        assert_eq!(display_model_id("Gemini 4 Neon (Medium)"), "gemini-4-neon");
    }

    #[test]
    fn decodes_file_uris() {
        assert_eq!(file_uri_to_path("file:///i%3A/GTA6"), "I:\\GTA6");
        assert_eq!(
            file_uri_to_path("file:///home/user/project"),
            "/home/user/project"
        );
    }

    #[test]
    fn cleans_user_request_prompt() {
        assert_eq!(
            clean_user_prompt(
                "<USER_REQUEST>\nFix parser\n</USER_REQUEST>\n<ADDITIONAL_METADATA>x"
            ),
            "Fix parser"
        );
    }

    #[test]
    fn reads_conversation_summary_index() {
        let dir = std::env::temp_dir().join(format!("tt-agy-index-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("conversation_summaries.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id text PRIMARY KEY,
                    title text NOT NULL DEFAULT '',
                    workspace_uris text NOT NULL,
                    last_modified_time datetime NOT NULL
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)",
                params![
                    "cascade-1",
                    "Indexed conversation",
                    r#"["file:///i%3A/GTA6","file:///i%3A/vice-runtime"]"#,
                    "2026-11-26 15:51:31.0000000+00:00"
                ],
            )
            .unwrap();
        }

        let index = read_summary_index(&db).unwrap();
        let meta = index.get("cascade-1").unwrap();
        assert_eq!(meta.title, "Indexed conversation");
        assert_eq!(meta.cwd, "I:\\GTA6");
        assert_eq!(meta.last_modified, 1_795_708_291);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "requires real Antigravity data on this machine"]
    fn scan_real_antigravity_data() {
        let started = std::time::Instant::now();
        let mut cache = FileCache::default();
        let mut errors = Vec::new();
        let source = scan(&mut cache, &mut errors);
        let models = source
            .records
            .iter()
            .map(|r| r.model.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        eprintln!(
            "antigravity: {} records in {:?}, models={models:?}, errors={errors:?}",
            source.records.len(),
            started.elapsed(),
        );
        assert!(!source.records.is_empty());

        let started = std::time::Instant::now();
        let mut errors = Vec::new();
        let cached = scan(&mut cache, &mut errors);
        eprintln!(
            "antigravity cached: {} records in {:?}, errors={errors:?}",
            cached.records.len(),
            started.elapsed(),
        );
        assert_eq!(cached.records.len(), source.records.len());
    }
}
