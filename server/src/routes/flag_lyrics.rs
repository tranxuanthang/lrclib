use crate::{
    entities::lyrics::LyricsEdition, errors::ApiError, repositories::track_repository,
    utils::is_valid_publish_token, AppState,
};
use anyhow::Result;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use axum_macros::debug_handler;
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FlagLyricsRequest {
    track_id: i64,
    #[serde(default)]
    edition: LyricsEdition,
    content: Option<String>,
}

#[debug_handler]
pub async fn route(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    Json(payload): Json<FlagLyricsRequest>,
) -> Result<StatusCode, ApiError> {
    match headers.get("X-Publish-Token") {
        Some(publish_token) => {
            let is_valid =
                is_valid_publish_token(publish_token.to_str()?, &state.challenge_cache).await;

            if is_valid {
                let mut conn = state.pool.get()?;
                let flagged = track_repository::flag_track_last_lyrics(
                    payload.track_id,
                    payload.edition,
                    payload.content.as_deref().unwrap_or_default(),
                    &mut conn,
                )?;
                if !flagged {
                    return Err(ApiError::TrackNotFoundError);
                }

                Ok(StatusCode::CREATED)
            } else {
                Err(ApiError::IncorrectPublishTokenError)
            }
        }
        None => Err(ApiError::IncorrectPublishTokenError),
    }
}
