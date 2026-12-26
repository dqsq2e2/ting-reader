use crate::core::app::error::{Result, TingError};
use crate::db::manager::DatabaseManager;
use crate::db::models::{Book, Favorite};
use crate::db::repository::book::map_book_row;
use std::sync::Arc;

/// Repository for Favorite entities
pub struct FavoriteRepository {
    db: Arc<DatabaseManager>,
}

impl FavoriteRepository {
    /// Create a new FavoriteRepository
    pub fn new(db: Arc<DatabaseManager>) -> Self {
        Self { db }
    }

    /// Get all favorites for a user
    pub async fn get_by_user(&self, user_id: &str) -> Result<Vec<Favorite>> {
        let user_id = user_id.to_string();
        self.db
            .execute(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, user_id, book_id, created_at \
                 FROM favorites WHERE user_id = ? ORDER BY created_at DESC",
                    )
                    .map_err(TingError::DatabaseError)?;

                let favorites = stmt
                    .query_map([&user_id], |row| {
                        Ok(Favorite {
                            id: row.get(0)?,
                            user_id: row.get(1)?,
                            book_id: row.get(2)?,
                            created_at: row.get(3)?,
                        })
                    })
                    .map_err(TingError::DatabaseError)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(TingError::DatabaseError)?;

                Ok(favorites)
            })
            .await
    }

    /// Get all accessible favorite books for a user in a single query.
    pub async fn get_books_for_user(&self, user_id: &str, is_admin: bool) -> Result<Vec<Book>> {
        let user_id = user_id.to_string();
        self.db
            .execute(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT b.id, b.library_id, b.title, b.author, b.narrator, b.cover_url,
                                b.theme_color, b.description, b.skip_intro, b.skip_outro, b.path,
                                b.hash, b.tags, b.genre, b.year, b.created_at, b.manual_corrected,
                                b.match_pattern, b.chapter_regex
                         FROM favorites f
                         JOIN books b ON b.id = f.book_id
                         WHERE f.user_id = ?1
                           AND (?2
                                OR EXISTS (SELECT 1 FROM user_library_access WHERE library_id = b.library_id AND user_id = ?1)
                                OR EXISTS (SELECT 1 FROM user_book_access WHERE book_id = b.id AND user_id = ?1))
                         ORDER BY f.created_at DESC",
                    )
                    .map_err(TingError::DatabaseError)?;
                let books = stmt
                    .query_map(rusqlite::params![&user_id, is_admin], map_book_row)
                    .map_err(TingError::DatabaseError)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(TingError::DatabaseError)?;
                Ok(books)
            })
            .await
    }

    /// Check if a book is favorited
    pub async fn is_favorited(&self, user_id: &str, book_id: &str) -> Result<bool> {
        let user_id = user_id.to_string();
        let book_id = book_id.to_string();
        self.db
            .execute(move |conn| {
                let count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM favorites WHERE user_id = ? AND book_id = ?",
                        rusqlite::params![&user_id, &book_id],
                        |row| row.get(0),
                    )
                    .map_err(TingError::DatabaseError)?;
                Ok(count > 0)
            })
            .await
    }

    /// Add a favorite
    pub async fn add(&self, favorite: &Favorite) -> Result<()> {
        let favorite = favorite.clone();
        self.db
            .execute(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO favorites (id, user_id, book_id) VALUES (?, ?, ?)",
                    rusqlite::params![&favorite.id, &favorite.user_id, &favorite.book_id,],
                )
                .map_err(TingError::DatabaseError)?;
                Ok(())
            })
            .await
    }

    /// Remove a favorite
    pub async fn remove(&self, user_id: &str, book_id: &str) -> Result<()> {
        let user_id = user_id.to_string();
        let book_id = book_id.to_string();
        self.db
            .execute(move |conn| {
                conn.execute(
                    "DELETE FROM favorites WHERE user_id = ? AND book_id = ?",
                    rusqlite::params![&user_id, &book_id],
                )
                .map_err(TingError::DatabaseError)?;
                Ok(())
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn get_books_for_user_filters_by_access_for_non_admin() {
        let db = Arc::new(DatabaseManager::new_in_memory().unwrap());
        db.execute(|conn| {
            conn.execute_batch(
                "INSERT INTO users (id, username, password_hash, role) VALUES ('u1', 'reader', 'hash', 'user');
                 INSERT INTO libraries (id, name, type, url) VALUES ('lib1', 'Public', 'local', ''), ('lib2', 'Private', 'local', '');
                 INSERT INTO books (id, library_id, title, path, hash) VALUES ('b1', 'lib1', 'Allowed', '/b1', 'h1'), ('b2', 'lib2', 'Denied', '/b2', 'h2');
                 INSERT INTO user_library_access (user_id, library_id) VALUES ('u1', 'lib1');
                 INSERT INTO favorites (id, user_id, book_id) VALUES ('f1', 'u1', 'b1'), ('f2', 'u1', 'b2');",
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let repo = FavoriteRepository::new(db);
        let user_books = repo.get_books_for_user("u1", false).await.unwrap();
        assert_eq!(user_books.len(), 1);
        assert_eq!(user_books[0].id, "b1");

        let admin_books = repo.get_books_for_user("u1", true).await.unwrap();
        assert_eq!(admin_books.len(), 2);
    }
}
