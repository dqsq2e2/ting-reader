use crate::api::{require_admin, state::AppState};
use crate::auth::middleware::AuthUser;
use crate::core::app::error::{InputErrorKind, Result, TaskErrorKind, TingError};
use axum::{
    body::Body,
    extract::{Multipart, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

pub async fn export_backup(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse> {
    require_admin(&user)?;
    let db = state.book_repo.db().clone();
    let file = tokio::task::spawn_blocking(move || db.export_catalog())
        .await
        .map_err(|e| TingError::task(TaskErrorKind::Join, "backup.export", e.to_string()))??;
    let size = file.as_file().metadata()?.len();
    let stream = ReaderStream::new(tokio::fs::File::from_std(file.into_file()));
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.sqlite3".to_owned()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=ting-reader.sqlite".to_owned(),
            ),
        ],
        Body::from_stream(stream),
    ))
}

pub async fn stage_backup(
    State(state): State<AppState>,
    user: AuthUser,
    mut form: Multipart,
) -> Result<StatusCode> {
    require_admin(&user)?;
    let db = state.book_repo.db().clone();
    let invalid = || {
        TingError::invalid_request(
            InputErrorKind::InvalidFormat,
            "backup.upload",
            "Expected one SQLite backup file".into(),
        )
    };
    let mut part = form
        .next_field()
        .await
        .map_err(|_| invalid())?
        .filter(|f| f.name() == Some("backup"))
        .ok_or_else(invalid)?;
    let (file, path) = tempfile::NamedTempFile::new_in(
        db.db_path().parent().unwrap_or(std::path::Path::new(".")),
    )?
    .into_parts();
    let mut output = tokio::fs::File::from_std(file);
    while let Some(chunk) = part.chunk().await.map_err(|_| invalid())? {
        output.write_all(&chunk).await?;
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    tokio::task::spawn_blocking(move || db.stage_restore(path))
        .await
        .map_err(|e| TingError::task(TaskErrorKind::Join, "backup.upload", e.to_string()))??;
    Ok(StatusCode::ACCEPTED)
}

pub async fn cancel_restore(State(state): State<AppState>, user: AuthUser) -> Result<StatusCode> {
    require_admin(&user)?;
    if let Err(e) = tokio::fs::remove_file(state.book_repo.db().pending_backup()).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn restore_status(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<impl IntoResponse> {
    require_admin(&user)?;
    let pending = state.book_repo.db().has_pending_backup()?;
    Ok(axum::Json(serde_json::json!({ "pending": pending })))
}
