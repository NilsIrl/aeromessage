//! Aeromessage - Tauri app entry point.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use aeromessage::{Database, Conversation, ContactResolver, send_message, mark_as_read, MatrixClient, Platform};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::process::Command;
use tauri::State;
use tokio::sync::RwLock as AsyncRwLock;

/// Application state shared across commands.
struct AppState {
    drafts: Mutex<HashMap<i64, String>>,
    committed: Mutex<HashMap<i64, String>>,
    later: Mutex<HashSet<i64>>,
    ignored: Mutex<HashSet<String>>,
    contacts: Mutex<ContactResolver>,
    /// Matrix client for Matrix.org messaging
    matrix: AsyncRwLock<MatrixClient>,
    /// Map of chat_id to platform for routing sends
    platform_map: Mutex<HashMap<i64, Platform>>,
    /// Map of chat_id to chat_identifier for Matrix rooms
    matrix_room_map: Mutex<HashMap<i64, String>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            drafts: Mutex::new(HashMap::new()),
            committed: Mutex::new(HashMap::new()),
            later: Mutex::new(HashSet::new()),
            ignored: Mutex::new(HashSet::new()),
            contacts: Mutex::new(ContactResolver::new()),
            matrix: AsyncRwLock::new(MatrixClient::new()),
            platform_map: Mutex::new(HashMap::new()),
            matrix_room_map: Mutex::new(HashMap::new()),
        }
    }
}

#[tauri::command]
async fn get_conversations(state: State<'_, AppState>) -> Result<Vec<Conversation>, String> {
    let mut all_convs = Vec::new();

    // Get iMessage conversations
    let path = Database::default_path();
    if let Ok(db) = Database::open(&path) {
        if let Ok(mut convs) = db.unread_conversations() {
            // Resolve contact names
            if let Ok(contacts) = state.contacts.lock() {
                for conv in &mut convs {
                    if conv.display_name.is_none() || conv.display_name.as_ref().map(|s| s.is_empty()).unwrap_or(false) {
                        if conv.is_group() {
                            // For groups, resolve participant names
                            let names: Vec<String> = conv.participants.iter()
                                .filter_map(|p| contacts.resolve(p).map(|n| {
                                    // Use first name only for groups
                                    n.split_whitespace().next().unwrap_or(n).to_string()
                                }))
                                .collect();

                            if !names.is_empty() {
                                conv.resolved_name = Some(names.join(", "));
                            }
                        } else {
                            // For 1:1 chats, resolve the identifier
                            if let Some(name) = contacts.resolve(&conv.chat_identifier) {
                                conv.resolved_name = Some(name.to_string());
                            }
                        }
                    }
                }
            }

            // Track platform for each conversation
            if let Ok(mut platform_map) = state.platform_map.lock() {
                for conv in &convs {
                    platform_map.insert(conv.chat_id, Platform::IMessage);
                }
            }

            all_convs.extend(convs);
        }
    }

    // Get Matrix rooms if logged in
    {
        let matrix = state.matrix.read().await;
        if matrix.is_logged_in() {
            if let Ok(matrix_convs) = matrix.unread_rooms().await {
                // Track platform and room mapping for Matrix conversations
                if let (Ok(mut platform_map), Ok(mut room_map)) =
                    (state.platform_map.lock(), state.matrix_room_map.lock())
                {
                    for conv in &matrix_convs {
                        platform_map.insert(conv.chat_id, Platform::Matrix);
                        room_map.insert(conv.chat_id, conv.chat_identifier.clone());
                    }
                }
                all_convs.extend(matrix_convs);
            }
        }
    }

    // Sort all conversations by last message date
    all_convs.sort_by(|a, b| b.last_message_date.cmp(&a.last_message_date));

    Ok(all_convs)
}

#[tauri::command]
fn save_draft(chat_id: i64, text: String, state: State<AppState>) -> Result<String, String> {
    let mut drafts = state.drafts.lock().map_err(|e| e.to_string())?;
    let mut committed = state.committed.lock().map_err(|e| e.to_string())?;
    
    // Remove from committed if editing
    committed.remove(&chat_id);
    
    let result = if text.trim().is_empty() {
        drafts.remove(&chat_id);
        "empty"
    } else {
        drafts.insert(chat_id, text);
        "draft"
    };
    
    Ok(result.to_string())
}

#[tauri::command]
fn commit_message(chat_id: i64, text: String, state: State<AppState>) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("No text provided".to_string());
    }
    
    let mut drafts = state.drafts.lock().map_err(|e| e.to_string())?;
    let mut committed = state.committed.lock().map_err(|e| e.to_string())?;
    
    drafts.remove(&chat_id);
    committed.insert(chat_id, text);
    
    Ok("committed".to_string())
}

#[tauri::command]
fn toggle_later(chat_id: i64, state: State<AppState>) -> Result<bool, String> {
    let mut later = state.later.lock().map_err(|e| e.to_string())?;
    let mut drafts = state.drafts.lock().map_err(|e| e.to_string())?;
    let mut committed = state.committed.lock().map_err(|e| e.to_string())?;
    
    let is_later = if later.contains(&chat_id) {
        later.remove(&chat_id);
        false
    } else {
        later.insert(chat_id);
        drafts.remove(&chat_id);
        committed.remove(&chat_id);
        true
    };
    
    Ok(is_later)
}

#[tauri::command]
fn toggle_ignore(chat_identifier: String, state: State<AppState>) -> Result<bool, String> {
    let mut ignored = state.ignored.lock().map_err(|e| e.to_string())?;
    
    let is_ignored = if ignored.contains(&chat_identifier) {
        ignored.remove(&chat_identifier);
        false
    } else {
        ignored.insert(chat_identifier);
        true
    };
    
    Ok(is_ignored)
}

#[tauri::command]
async fn send_all(state: State<'_, AppState>) -> Result<Vec<SendResult>, String> {
    let mut results = Vec::new();

    // Get committed messages and platform/room mappings
    let to_send: Vec<(i64, String)>;
    let platform_map: HashMap<i64, Platform>;
    let room_map: HashMap<i64, String>;
    {
        let mut committed = state.committed.lock().map_err(|e| e.to_string())?;
        to_send = committed.drain().collect();
        platform_map = state.platform_map.lock().map_err(|e| e.to_string())?.clone();
        room_map = state.matrix_room_map.lock().map_err(|e| e.to_string())?.clone();
    }

    // Build iMessage conversation map
    let mut imessage_conv_map: HashMap<i64, Conversation> = HashMap::new();
    let path = Database::default_path();
    if let Ok(db) = Database::open(&path) {
        if let Ok(convs) = db.unread_conversations() {
            for conv in convs {
                imessage_conv_map.insert(conv.chat_id, conv);
            }
        }
    }

    for (chat_id, text) in to_send {
        let platform = platform_map.get(&chat_id).copied().unwrap_or(Platform::IMessage);

        match platform {
            Platform::IMessage => {
                if let Some(conv) = imessage_conv_map.get(&chat_id) {
                    let success = send_message(&conv.chat_identifier, &text, conv.is_group()).is_ok();
                    if success {
                        let _ = mark_as_read(&conv.chat_identifier);
                    }
                    results.push(SendResult {
                        chat_id,
                        success,
                        name: conv.name().to_string(),
                        platform: Platform::IMessage,
                    });
                }
            }
            Platform::Matrix => {
                if let Some(room_id) = room_map.get(&chat_id) {
                    let matrix = state.matrix.read().await;
                    let success = matrix.send_message(room_id, &text).await.is_ok();
                    if success {
                        let _ = matrix.mark_as_read(room_id).await;
                    }
                    results.push(SendResult {
                        chat_id,
                        success,
                        name: room_id.clone(),
                        platform: Platform::Matrix,
                    });
                }
            }
        }
    }

    Ok(results)
}

#[tauri::command]
async fn mark_read(chat_identifier: String, chat_id: i64, state: State<'_, AppState>) -> Result<usize, String> {
    // Determine platform for this chat
    let platform = state.platform_map.lock()
        .map_err(|e| e.to_string())?
        .get(&chat_id)
        .copied()
        .unwrap_or(Platform::IMessage);

    match platform {
        Platform::IMessage => {
            mark_as_read(&chat_identifier).map_err(|e| e.to_string())
        }
        Platform::Matrix => {
            let matrix = state.matrix.read().await;
            matrix.mark_as_read(&chat_identifier).await.map_err(|e| e.to_string())?;
            Ok(1)
        }
    }
}

#[derive(serde::Serialize)]
struct SendResult {
    chat_id: i64,
    success: bool,
    name: String,
    platform: Platform,
}

#[tauri::command]
async fn get_state(state: State<'_, AppState>) -> Result<StateSnapshot, String> {
    let drafts = state.drafts.lock().map_err(|e| e.to_string())?;
    let committed = state.committed.lock().map_err(|e| e.to_string())?;
    let later = state.later.lock().map_err(|e| e.to_string())?;
    let ignored = state.ignored.lock().map_err(|e| e.to_string())?;

    let matrix = state.matrix.read().await;

    Ok(StateSnapshot {
        drafts: drafts.clone(),
        committed: committed.clone(),
        later: later.iter().cloned().collect(),
        ignored: ignored.iter().cloned().collect(),
        matrix_logged_in: matrix.is_logged_in(),
        matrix_user_id: matrix.user_id().map(|u| u.to_string()),
    })
}

#[derive(serde::Serialize)]
struct StateSnapshot {
    drafts: HashMap<i64, String>,
    committed: HashMap<i64, String>,
    later: Vec<i64>,
    ignored: Vec<String>,
    matrix_logged_in: bool,
    matrix_user_id: Option<String>,
}

#[tauri::command]
fn open_full_disk_access() -> Result<(), String> {
    Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    Command::new("open")
        .arg(&url)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
fn load_contacts(state: State<AppState>) -> Result<usize, String> {
    let mut contacts = state.contacts.lock().map_err(|e| e.to_string())?;
    contacts.load_macos_contacts()
}

// Matrix commands

#[tauri::command]
async fn matrix_login(
    homeserver: String,
    username: String,
    password: String,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let mut matrix = state.matrix.write().await;
    matrix
        .login(&homeserver, &username, &password)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn matrix_logout(state: State<'_, AppState>) -> Result<(), String> {
    let mut matrix = state.matrix.write().await;
    matrix.logout().await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn matrix_status(state: State<'_, AppState>) -> Result<MatrixStatus, String> {
    let matrix = state.matrix.read().await;
    Ok(MatrixStatus {
        logged_in: matrix.is_logged_in(),
        user_id: matrix.user_id().map(|u| u.to_string()),
    })
}

#[tauri::command]
async fn matrix_mark_read(room_id: String, state: State<'_, AppState>) -> Result<(), String> {
    let matrix = state.matrix.read().await;
    matrix.mark_as_read(&room_id).await.map_err(|e| e.to_string())
}

#[derive(serde::Serialize)]
struct MatrixStatus {
    logged_in: bool,
    user_id: Option<String>,
}

#[tauri::command]
fn get_attachment(path: String) -> Result<Vec<u8>, String> {
    let home = dirs::home_dir().ok_or("Cannot find home directory")?;
    let attachments_dir = home.join("Library/Messages/Attachments");
    let full_path = attachments_dir.join(&path);
    
    // Resolve to prevent path traversal
    let canonical = full_path.canonicalize().map_err(|e| e.to_string())?;
    let canonical_base = attachments_dir.canonicalize().map_err(|e| e.to_string())?;
    
    if !canonical.starts_with(&canonical_base) {
        return Err("Access denied".to_string());
    }
    
    // Read the file
    let data = std::fs::read(&canonical).map_err(|e| e.to_string())?;
    
    // Convert HEIC to JPEG if needed
    let extension = canonical.extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    
    if extension == "heic" || extension == "heif" {
        let cache_dir = home.join("Library/Caches/Aeromessage");
        std::fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
        
        let cache_key = path.replace('/', "_").replace('.', "_") + ".jpg";
        let cached_path = cache_dir.join(&cache_key);
        
        if !cached_path.exists() {
            Command::new("sips")
                .args(["-s", "format", "jpeg", "-s", "formatOptions", "80"])
                .arg(&canonical)
                .arg("--out")
                .arg(&cached_path)
                .output()
                .map_err(|e| e.to_string())?;
        }
        
        if cached_path.exists() {
            return std::fs::read(&cached_path).map_err(|e| e.to_string());
        }
    }
    
    Ok(data)
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            get_conversations,
            save_draft,
            commit_message,
            toggle_later,
            toggle_ignore,
            send_all,
            mark_read,
            get_state,
            get_version,
            open_full_disk_access,
            open_url,
            load_contacts,
            get_attachment,
            // Matrix commands
            matrix_login,
            matrix_logout,
            matrix_status,
            matrix_mark_read,
        ])
        .run(tauri::generate_context!())
        .expect("error running tauri application");
}
