//! Matrix.org client integration.

use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use matrix_sdk::{
    config::SyncSettings,
    ruma::{
        api::client::filter::{FilterDefinition, RoomEventFilter, RoomFilter},
        events::room::message::{MessageType, RoomMessageEventContent, SyncRoomMessageEvent},
        OwnedRoomId, OwnedUserId, RoomId,
    },
    Client, Room, RoomState,
};
use thiserror::Error;
use tokio::sync::RwLock;

use crate::models::{Conversation, Message, Platform};

#[derive(Error, Debug)]
pub enum MatrixError {
    #[error("Matrix SDK error: {0}")]
    Sdk(#[from] matrix_sdk::Error),
    #[error("HTTP error: {0}")]
    Http(#[from] matrix_sdk::HttpError),
    #[error("Not logged in")]
    NotLoggedIn,
    #[error("Invalid homeserver URL: {0}")]
    InvalidUrl(String),
    #[error("Room not found: {0}")]
    RoomNotFound(String),
    #[error("ID parse error: {0}")]
    IdParse(#[from] ruma::IdParseError),
}

/// Matrix client wrapper for Aeromessage.
pub struct MatrixClient {
    client: Option<Client>,
    data_dir: PathBuf,
}

impl MatrixClient {
    /// Create a new Matrix client wrapper.
    pub fn new() -> Self {
        let data_dir = dirs::data_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("aeromessage")
            .join("matrix");

        Self {
            client: None,
            data_dir,
        }
    }

    /// Check if currently logged in.
    pub fn is_logged_in(&self) -> bool {
        self.client
            .as_ref()
            .map(|c| c.logged_in())
            .unwrap_or(false)
    }

    /// Get the logged in user ID.
    pub fn user_id(&self) -> Option<OwnedUserId> {
        self.client.as_ref().and_then(|c| c.user_id().map(|u| u.to_owned()))
    }

    /// Login to a Matrix homeserver with username and password.
    pub async fn login(
        &mut self,
        homeserver: &str,
        username: &str,
        password: &str,
    ) -> Result<String, MatrixError> {
        // Parse homeserver URL
        let homeserver_url = if homeserver.starts_with("http") {
            homeserver.to_string()
        } else {
            format!("https://{}", homeserver)
        };

        // Create data directory
        std::fs::create_dir_all(&self.data_dir).ok();

        // Build client (in-memory store for simplicity)
        let client = Client::builder()
            .homeserver_url(&homeserver_url)
            .build()
            .await?;

        // Login
        client
            .matrix_auth()
            .login_username(username, password)
            .initial_device_display_name("Aeromessage")
            .await?;

        let user_id = client
            .user_id()
            .map(|u| u.to_string())
            .unwrap_or_default();

        self.client = Some(client);

        Ok(user_id)
    }

    /// Restore session from stored credentials.
    /// Note: With in-memory store, sessions don't persist across restarts.
    /// Returns false since no persistent session is available.
    pub async fn restore_session(&mut self, _homeserver: &str) -> Result<bool, MatrixError> {
        // Without persistent storage, we cannot restore sessions
        Ok(false)
    }

    /// Logout and clear session.
    pub async fn logout(&mut self) -> Result<(), MatrixError> {
        if let Some(client) = self.client.take() {
            client.matrix_auth().logout().await.ok();
        }
        // Clear stored data
        std::fs::remove_dir_all(&self.data_dir).ok();
        Ok(())
    }

    /// Sync with the server to get latest state.
    pub async fn sync(&self) -> Result<(), MatrixError> {
        let client = self.client.as_ref().ok_or(MatrixError::NotLoggedIn)?;

        // Do a quick sync with limited timeline
        let filter = FilterDefinition {
            room: Some(RoomFilter {
                timeline: Some(RoomEventFilter {
                    limit: Some(20u32.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let settings = SyncSettings::default()
            .filter(filter.into())
            .timeout(std::time::Duration::from_secs(10));

        client.sync_once(settings).await?;
        Ok(())
    }

    /// Get rooms with unread messages.
    pub async fn unread_rooms(&self) -> Result<Vec<Conversation>, MatrixError> {
        let client = self.client.as_ref().ok_or(MatrixError::NotLoggedIn)?;

        // Sync first to get latest state
        self.sync().await?;

        let mut conversations = Vec::new();

        for room in client.joined_rooms() {
            let unread_count = room.unread_notification_counts().notification_count;

            if unread_count > 0 {
                let conv = self.room_to_conversation(&room, unread_count as i64).await?;
                conversations.push(conv);
            }
        }

        // Sort by last message date, most recent first
        conversations.sort_by(|a, b| b.last_message_date.cmp(&a.last_message_date));

        Ok(conversations)
    }

    /// Convert a Matrix room to a Conversation.
    async fn room_to_conversation(
        &self,
        room: &Room,
        unread_count: i64,
    ) -> Result<Conversation, MatrixError> {
        let room_id = room.room_id().to_string();
        let display_name = room.display_name().await.ok().map(|n| n.to_string());

        // Get room members for participants
        let members = room.members(matrix_sdk::RoomMemberships::ACTIVE).await.unwrap_or_default();
        let participants: Vec<String> = members
            .iter()
            .filter(|m| Some(m.user_id()) != self.user_id().as_deref())
            .map(|m| {
                m.display_name()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| m.user_id().to_string())
            })
            .collect();

        // Determine if group (more than 2 members including self)
        let is_group = members.len() > 2;
        let style = if is_group { 43 } else { 45 };

        // Load recent messages
        let messages = self.load_room_messages(room).await?;

        // Get last message date
        let last_message_date = messages
            .last()
            .map(|m| m.date)
            .unwrap_or_else(Utc::now);

        Ok(Conversation {
            chat_id: room_id_to_i64(&room_id),
            display_name,
            chat_identifier: room_id,
            style,
            unread_count,
            last_message_date,
            messages,
            participants,
            resolved_name: None,
            platform: Platform::Matrix,
        })
    }

    /// Load recent messages from a room.
    async fn load_room_messages(&self, room: &Room) -> Result<Vec<Message>, MatrixError> {
        let mut messages = Vec::new();
        let my_user_id = self.user_id();

        // Get messages from the room's timeline
        let mut options = matrix_sdk::room::MessagesOptions::backward();
        options.limit = 15u32.into();

        if let Ok(response) = room.messages(options).await {
            for event in response.chunk.iter().rev() {
                if let Ok(timeline_event) = event.event.deserialize() {
                    if let matrix_sdk::ruma::events::AnyTimelineEvent::MessageLike(
                        matrix_sdk::ruma::events::AnyMessageLikeEvent::RoomMessage(msg_event),
                    ) = timeline_event
                    {
                        let original = msg_event.as_original();
                        if let Some(original) = original {
                            let is_from_me = my_user_id
                                .as_ref()
                                .map(|uid| original.sender == *uid)
                                .unwrap_or(false);

                            let text = match &original.content.msgtype {
                                MessageType::Text(t) => t.body.clone(),
                                MessageType::Notice(n) => n.body.clone(),
                                MessageType::Emote(e) => format!("* {}", e.body),
                                MessageType::Image(_) => "[Image]".to_string(),
                                MessageType::File(f) => format!("[File: {}]", f.body),
                                MessageType::Video(_) => "[Video]".to_string(),
                                MessageType::Audio(_) => "[Audio]".to_string(),
                                _ => "[Message]".to_string(),
                            };

                            let date = DateTime::from_timestamp_millis(
                                original.origin_server_ts.as_secs().try_into().unwrap_or(0)
                                    * 1000
                                    + (original.origin_server_ts.as_secs() % 1000) as i64,
                            )
                            .unwrap_or_else(Utc::now);

                            messages.push(Message {
                                rowid: event_id_to_i64(&original.event_id.to_string()),
                                guid: original.event_id.to_string(),
                                text,
                                date,
                                is_from_me,
                                sender: Some(original.sender.to_string()),
                                attachments: vec![],
                                reactions: vec![],
                            });
                        }
                    }
                }
            }
        }

        Ok(messages)
    }

    /// Send a message to a Matrix room.
    pub async fn send_message(&self, room_id: &str, text: &str) -> Result<(), MatrixError> {
        let client = self.client.as_ref().ok_or(MatrixError::NotLoggedIn)?;

        let room_id: OwnedRoomId = room_id.parse()?;
        let room = client
            .get_room(&room_id)
            .ok_or_else(|| MatrixError::RoomNotFound(room_id.to_string()))?;

        let content = RoomMessageEventContent::text_plain(text);
        room.send(content).await?;

        Ok(())
    }

    /// Mark a room as read.
    pub async fn mark_as_read(&self, room_id: &str) -> Result<(), MatrixError> {
        let client = self.client.as_ref().ok_or(MatrixError::NotLoggedIn)?;

        let room_id: OwnedRoomId = room_id.parse()?;
        let room = client
            .get_room(&room_id)
            .ok_or_else(|| MatrixError::RoomNotFound(room_id.to_string()))?;

        // Mark room as read by sending a read receipt for the latest event
        room.mark_as_read().await?;

        Ok(())
    }
}

impl Default for MatrixClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Convert a room ID string to an i64 for compatibility with existing chat_id field.
/// Uses a hash of the room ID.
fn room_id_to_i64(room_id: &str) -> i64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    room_id.hash(&mut hasher);
    hasher.finish() as i64
}

/// Convert an event ID string to an i64 for compatibility with existing rowid field.
fn event_id_to_i64(event_id: &str) -> i64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    event_id.hash(&mut hasher);
    hasher.finish() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_room_id_to_i64() {
        let room_id = "!abc123:matrix.org";
        let id = room_id_to_i64(room_id);
        // Should be consistent
        assert_eq!(id, room_id_to_i64(room_id));
        // Different IDs should (usually) hash differently
        assert_ne!(id, room_id_to_i64("!xyz789:matrix.org"));
    }

    #[test]
    fn test_matrix_client_new() {
        let client = MatrixClient::new();
        assert!(!client.is_logged_in());
        assert!(client.user_id().is_none());
    }
}
