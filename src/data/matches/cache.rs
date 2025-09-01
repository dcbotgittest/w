use serde_json::Value;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use tokio::fs;

// --------------------- Stored bincode+zstd (.bin.zst) helpers for full match JSON ---------------------
fn stored_base_dir() -> PathBuf {
    PathBuf::from("src\\data\\matches")
}

pub async fn save_match_value_to_disk(
    base_dir: &Path,
    match_id: &str,
    value: &Value,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(parent) = base_dir.parent() {
        let _ = fs::create_dir_all(parent).await;
    }
    let file = base_dir.join(format!("{}.bin.zst", match_id));
    if let Some(parent) = file.parent() {
        let _ = fs::create_dir_all(parent).await;
    }
    let encoded = bincode::serde::encode_to_vec(value, bincode::config::standard())?;
    let compressed = zstd::stream::encode_all(Cursor::new(encoded), 3)?;
    let tmp = file.with_extension("bin.zst.tmp");
    fs::write(&tmp, &compressed).await?;
    match fs::rename(&tmp, &file).await {
        Ok(_) => {}
        Err(_) => {
            fs::write(&file, &compressed).await?;
            let _ = fs::remove_file(&tmp).await;
        }
    }
    Ok(file)
}

pub async fn list_all_stored_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![stored_base_dir()];
    while let Some(dir) = stack.pop() {
        let mut rd = match fs::read_dir(&dir).await {
            Ok(r) => r,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.ends_with(".bin.zst"))
                .unwrap_or(false)
            {
                out.push(p);
            }
        }
    }
    out
}

pub async fn load_stored_value(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).await.ok()?;

    if let Ok(decompressed) = zstd::stream::decode_all(Cursor::new(&bytes)) {
        if let Ok((val, _)) = bincode::serde::decode_from_slice::<Value, _>(&decompressed, bincode::config::standard()) {
            return Some(val);
        }
        if let Ok(val) = serde_json::from_slice::<Value>(&decompressed) {
            return Some(val);
        }
    }

    if let Ok((val, _)) = bincode::serde::decode_from_slice::<Value, _>(&bytes, bincode::config::standard()) {
        return Some(val);
    }
    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
        return Some(val);
    }

    None
}

// --------- Player index for efficient puuid -> match file lookups ---------
fn index_base_dir(guild_id: &str) -> PathBuf {
    stored_base_dir().join(guild_id).join("players")
}

fn index_player_path(guild_id: &str, puuid: &str) -> PathBuf {
    index_base_dir(guild_id).join(format!("{}.bin.zst", puuid))
}

pub async fn update_player_index(guild_id: &str, puuid: &str, match_file: &Path) {
    let path = index_player_path(guild_id, puuid);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent).await;
    }
    let mut list: Vec<String> = if let Ok(bytes) = fs::read(&path).await {
        if let Ok(decompressed) = zstd::stream::decode_all(Cursor::new(bytes)) {
            if let Ok((v, _)) = bincode::serde::decode_from_slice::<Vec<String>, _>(&decompressed, bincode::config::standard()) {
                v
            } else { Vec::new() }
        } else { Vec::new() }
    } else { Vec::new() };

    let entry = match_file.to_string_lossy().to_string();
    if !list.iter().any(|e| e == &entry) {
        list.push(entry);
        if let Ok(encoded) = bincode::serde::encode_to_vec(&list, bincode::config::standard()) {
            if let Ok(comp) = zstd::stream::encode_all(Cursor::new(encoded), 3) {
                let tmp = path.with_extension("bin.zst.tmp");
                if fs::write(&tmp, &comp).await.is_ok() {
                    if fs::rename(&tmp, &path).await.is_err() {
                        let _ = fs::write(&path, &comp).await;
                        let _ = fs::remove_file(&tmp).await;
                    }
                }
            }
        }
    }
}

fn extract_puuids_from_value(val: &Value) -> Vec<String> {
    let data = val.get("data").unwrap_or(val);
    let mut puuids = Vec::new();

    // Case 1: data.players is an array
    if let Some(arr) = data.get("players").and_then(|v| v.as_array()) {
        for p in arr {
            if let Some(s) = p.get("puuid").and_then(|v| v.as_str()) {
                puuids.push(s.to_string());
            }
        }
        return puuids;
    }

    // Case 2: data.players.all is an array
    if let Some(arr) = data.get("players").and_then(|v| v.get("all")).and_then(|v| v.as_array()) {
        for p in arr {
            if let Some(s) = p.get("puuid").and_then(|v| v.as_str()) {
                puuids.push(s.to_string());
            }
        }
        return puuids;
    }

    // Case 3: data.players.{red,blue} arrays
    if let Some(players_obj) = data.get("players").and_then(|v| v.as_object()) {
        for team_key in ["red", "blue"] {
            if let Some(arr) = players_obj.get(team_key).and_then(|v| v.as_array()) {
                for p in arr {
                    if let Some(s) = p.get("puuid").and_then(|v| v.as_str()) {
                        puuids.push(s.to_string());
                    }
                }
            }
        }
    }

    puuids
}

pub async fn update_index_for_match(guild_id: &str, val: &Value, match_path: &Path) {
    let puuids = extract_puuids_from_value(val);
    for p in puuids {
        update_player_index(guild_id, &p, match_path).await;
    }
}

pub async fn find_stored_match_paths_by_puuid(guild_id: &str, puuid: &str, limit: usize) -> Vec<PathBuf> {
    let idx_path = index_player_path(guild_id, puuid);
    let mut out = Vec::new();
    if let Ok(bytes) = fs::read(&idx_path).await {
        if let Ok(decompressed) = zstd::stream::decode_all(Cursor::new(bytes)) {
            if let Ok((list, _)) = bincode::serde::decode_from_slice::<Vec<String>, _>(&decompressed, bincode::config::standard()) {
                for s in list.into_iter() {
                    if out.len() >= limit { break; }
                    out.push(PathBuf::from(s));
                }
            }
        }
    }
    out
}

pub async fn find_stored_matches_by_puuid(guild_id: &str, puuid: &str, limit: usize) -> Vec<Value> {
    let paths = find_stored_match_paths_by_puuid(guild_id, puuid, limit).await;
    let mut out = Vec::new();
    for p in paths {
        if let Some(val) = load_stored_value(&p).await {
            out.push(val);
        }
    }
    out
}
