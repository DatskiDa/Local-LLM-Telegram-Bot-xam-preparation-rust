use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProgressError {
    #[error("SQLite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExamSession {
    pub id: i64,
    pub question_ids: Vec<i64>,
    pub position: usize,
    pub pending_answer: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProgressStore {
    path: PathBuf,
}

impl ProgressStore {
    pub fn new(path: impl AsRef<Path>) -> Result<Self, ProgressError> {
        let store = Self {
            path: path.as_ref().to_path_buf(),
        };
        let db = store.connect()?;
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS sessions (
                id INTEGER PRIMARY KEY,
                chat_id INTEGER NOT NULL,
                user_id INTEGER NOT NULL,
                question_ids TEXT NOT NULL,
                position INTEGER NOT NULL DEFAULT 0,
                pending_answer TEXT,
                active INTEGER NOT NULL DEFAULT 1
            );
            CREATE UNIQUE INDEX IF NOT EXISTS active_session
                ON sessions (chat_id, user_id) WHERE active = 1;
            CREATE TABLE IF NOT EXISTS attempts (
                id INTEGER PRIMARY KEY,
                session_id INTEGER NOT NULL REFERENCES sessions(id),
                user_id INTEGER NOT NULL,
                question_id INTEGER NOT NULL,
                position INTEGER NOT NULL,
                is_correct INTEGER NOT NULL,
                UNIQUE (session_id, position)
            );
            CREATE INDEX IF NOT EXISTS attempts_by_user
                ON attempts (user_id, question_id, id);
            ",
        )?;
        Ok(store)
    }

    fn connect(&self) -> Result<Connection, ProgressError> {
        let db = Connection::open(&self.path)?;
        db.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(db)
    }

    fn deactivate(db: &Connection, chat_id: i64, user_id: i64) -> Result<(), ProgressError> {
        db.execute(
            "UPDATE sessions SET active = 0, pending_answer = NULL
             WHERE chat_id = ?1 AND user_id = ?2 AND active = 1",
            params![chat_id, user_id],
        )?;
        Ok(())
    }

    pub fn start(
        &self,
        chat_id: i64,
        user_id: i64,
        question_ids: Vec<i64>,
    ) -> Result<ExamSession, ProgressError> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        Self::deactivate(&tx, chat_id, user_id)?;
        let serialized = serde_json::to_string(&question_ids)?;
        tx.execute(
            "INSERT INTO sessions (chat_id, user_id, question_ids) VALUES (?1, ?2, ?3)",
            params![chat_id, user_id, serialized],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(ExamSession {
            id,
            question_ids,
            position: 0,
            pending_answer: None,
        })
    }

    pub fn active(&self, chat_id: i64, user_id: i64) -> Result<Option<ExamSession>, ProgressError> {
        let db = self.connect()?;
        let row: Option<(i64, String, i64, Option<String>)> = db
            .query_row(
                "SELECT id, question_ids, position, pending_answer FROM sessions
                 WHERE chat_id = ?1 AND user_id = ?2 AND active = 1",
                params![chat_id, user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((id, raw_ids, position, pending_answer)) => {
                let question_ids: Vec<i64> = serde_json::from_str(&raw_ids)?;
                Ok(Some(ExamSession {
                    id,
                    question_ids,
                    position: usize::try_from(position).unwrap_or(0),
                    pending_answer,
                }))
            }
        }
    }

    pub fn cancel(&self, chat_id: i64, user_id: i64) -> Result<(), ProgressError> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        Self::deactivate(&tx, chat_id, user_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn queue_answer(&self, session: &ExamSession, answer: &str) -> Result<bool, ProgressError> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let updated = tx.execute(
            "UPDATE sessions SET pending_answer = ?1
             WHERE id = ?2 AND position = ?3 AND active = 1 AND pending_answer IS NULL",
            params![answer, session.id, session.position as i64],
        )?;
        tx.commit()?;
        Ok(updated == 1)
    }

    pub fn grade(
        &self,
        session: &mut ExamSession,
        user_id: i64,
        question_id: i64,
        correct: bool,
    ) -> Result<bool, ProgressError> {
        let mut db = self.connect()?;
        let tx = db.transaction()?;
        let updated = tx.execute(
            "UPDATE sessions SET position = position + 1, pending_answer = NULL
             WHERE id = ?1 AND position = ?2 AND active = 1 AND pending_answer IS NOT NULL",
            params![session.id, session.position as i64],
        )?;
        if updated != 1 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO attempts (session_id, user_id, question_id, position, is_correct)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session.id,
                user_id,
                question_id,
                session.position as i64,
                i64::from(correct),
            ],
        )?;
        tx.commit()?;
        session.position += 1;
        session.pending_answer = None;
        Ok(true)
    }

    pub fn score(&self, session_id: i64) -> Result<(i64, i64), ProgressError> {
        let db = self.connect()?;
        let result = db.query_row(
            "SELECT COALESCE(SUM(is_correct), 0), COUNT(*) FROM attempts WHERE session_id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(result)
    }

    pub fn mistakes(&self, user_id: i64) -> Result<Vec<i64>, ProgressError> {
        let db = self.connect()?;
        let mut stmt = db.prepare(
            "SELECT question_id FROM attempts
             WHERE id IN (
                 SELECT MAX(id) FROM attempts WHERE user_id = ?1 GROUP BY question_id
             ) AND is_correct = 0
             ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![user_id], |r| r.get(0))?
            .collect::<Result<Vec<i64>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn pending_answer_survives_restart_without_reducing_grade() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("progress.sqlite3");
        let store = ProgressStore::new(&path).unwrap();

        let mut session = store.start(10, 11, vec![42, 43]).unwrap();
        assert!(store.queue_answer(&session, "мой ответ").unwrap());

        let restarted = ProgressStore::new(&path).unwrap();
        let mut pending = restarted.active(10, 11).unwrap().unwrap();
        assert_eq!(pending.position, 0);
        assert_eq!(pending.pending_answer.as_deref(), Some("мой ответ"));
        assert_eq!(restarted.score(session.id).unwrap(), (0, 0));
        assert_eq!(restarted.mistakes(11).unwrap(), Vec::<i64>::new());
        assert!(!restarted.queue_answer(&pending, "другой ответ").unwrap());
        assert!(restarted.grade(&mut pending, 11, 42, true).unwrap());
        assert!(!restarted.grade(&mut session, 11, 42, false).unwrap());
        assert_eq!(restarted.score(session.id).unwrap(), (1, 1));
        assert_eq!(restarted.active(10, 11).unwrap().unwrap().position, 1);
    }

    #[test]
    fn review_uses_latest_graded_attempt_for_each_user() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("progress.sqlite3");
        let store = ProgressStore::new(&path).unwrap();

        let mut first = store.start(10, 11, vec![42, 43]).unwrap();
        assert!(store.queue_answer(&first, "ошибка").unwrap());
        assert!(store.grade(&mut first, 11, 42, false).unwrap());
        assert!(store.queue_answer(&first, "ошибка").unwrap());
        assert!(store.grade(&mut first, 11, 43, false).unwrap());

        assert_eq!(store.mistakes(11).unwrap(), vec![42, 43]);
        assert_eq!(store.mistakes(12).unwrap(), Vec::<i64>::new());

        let mistakes = store.mistakes(11).unwrap();
        let mut retry = store.start(10, 11, mistakes).unwrap();
        assert!(store.queue_answer(&retry, "верно").unwrap());
        assert!(store.grade(&mut retry, 11, 42, true).unwrap());
        assert_eq!(store.mistakes(11).unwrap(), vec![43]);
        assert_eq!(store.score(first.id).unwrap(), (0, 2));
    }
}
