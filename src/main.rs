mod checker;
mod progress;
mod telegram;

use checker::{check_answer, CheckerConfig, DEFAULT_MODEL_NAME, DEFAULT_OLLAMA_URL};
use progress::{ExamSession, ProgressStore};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use telegram::{escape_html, InlineKeyboardButton, InlineKeyboardMarkup, TelegramClient, Update};
use tracing::{error, info, warn};

const DEFAULT_ALLOWED_USERS: &[i64] = &[123456789];

#[derive(Debug, Clone, Deserialize)]
struct Question {
    id: i64,
    question: String,
    correct_answer: String,
    #[serde(rename = "type", default = "default_question_type")]
    question_type: String,
    #[serde(default)]
    required_elements: Map<String, Value>,
    #[serde(default)]
    explanation: Option<String>,
}

fn default_question_type() -> String {
    "semantic".to_string()
}

struct AppState {
    tg: TelegramClient,
    checker: CheckerConfig,
    progress: ProgressStore,
    question_order: Vec<i64>,
    question_by_id: HashMap<i64, Question>,
    allowed_users: HashSet<i64>,
    mistakes_button: InlineKeyboardMarkup,
}

fn parse_allowed_users() -> HashSet<i64> {
    if let Ok(raw) = env::var("ALLOWED_USERS") {
        let parsed: HashSet<i64> = raw
            .split([',', ';', ' '])
            .filter_map(|s| s.trim().parse::<i64>().ok())
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    DEFAULT_ALLOWED_USERS.iter().copied().collect()
}

async fn send_current_question(state: &AppState, chat_id: i64, user_id: i64, session: &ExamSession) {
    if session.position >= session.question_ids.len() {
        let (correct, total) = state.progress.score(session.id).unwrap_or((0, 0));
        let percent = if total > 0 {
            ((correct as f64 / total as f64) * 1000.0).round() / 10.0
        } else {
            0.0
        };
        let has_mistakes = state
            .progress
            .mistakes(user_id)
            .unwrap_or_default()
            .iter()
            .any(|id| state.question_by_id.contains_key(id));
        let text = format!(
            "🏁 <b>Тренировка завершена</b>\n\nВерных ответов: <b>{correct} из {total}</b> ({percent}%)."
        );
        let markup = if has_mistakes {
            Some(&state.mistakes_button)
        } else {
            None
        };
        if let Err(e) = state.tg.send_message(chat_id, &text, markup).await {
            error!("Ошибка отправки итога: {e}");
        }
        let _ = state.progress.cancel(chat_id, user_id);
        return;
    }

    let question_id = session.question_ids[session.position];
    let Some(question) = state.question_by_id.get(&question_id) else {
        let _ = state.progress.cancel(chat_id, user_id);
        let _ = state
            .tg
            .send_message(
                chat_id,
                "Банк вопросов изменился. Начните новую тренировку через /exam.",
                None,
            )
            .await;
        return;
    };

    let text = format!(
        "❓ <b>Вопрос {}/{}</b>\n\n{}\n\n<i>Введите ответ сообщением в чат.</i>",
        session.position + 1,
        session.question_ids.len(),
        escape_html(&question.question)
    );
    if let Err(e) = state.tg.send_message(chat_id, &text, None).await {
        error!("Ошибка отправки вопроса: {e}");
    }
}

async fn begin_mistakes(state: &AppState, chat_id: i64, user_id: i64) {
    if matches!(state.progress.active(chat_id, user_id), Ok(Some(_))) {
        let _ = state
            .tg
            .send_message(
                chat_id,
                "Сначала завершите текущую тренировку или отправьте /cancel.",
                None,
            )
            .await;
        return;
    }
    let question_ids: Vec<i64> = state
        .progress
        .mistakes(user_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|id| state.question_by_id.contains_key(id))
        .collect();
    if question_ids.is_empty() {
        let _ = state
            .tg
            .send_message(
                chat_id,
                "Ошибок для повторения пока нет. Начните тренировку через /exam.",
                None,
            )
            .await;
        return;
    }
    match state.progress.start(chat_id, user_id, question_ids) {
        Ok(session) => send_current_question(state, chat_id, user_id, &session).await,
        Err(e) => error!("Ошибка запуска повторения ошибок: {e}"),
    }
}

async fn grade_pending(state: &AppState, chat_id: i64, user_id: i64, session: &mut ExamSession) {
    if session.position >= session.question_ids.len() {
        send_current_question(state, chat_id, user_id, session).await;
        return;
    }
    let question_id = session.question_ids[session.position];
    let Some(question) = state.question_by_id.get(&question_id) else {
        send_current_question(state, chat_id, user_id, session).await;
        return;
    };
    let Some(pending_answer) = session.pending_answer.clone() else {
        return;
    };

    let result = match check_answer(
        &state.checker,
        &question.question,
        &question.correct_answer,
        &pending_answer,
        &question.question_type,
        &question.required_elements,
    )
    .await
    {
        Ok(res) => res,
        Err(_) => {
            let _ = state
                .tg
                .send_message(
                    chat_id,
                    "Проверка сейчас недоступна. Ответ сохранён, балл не изменился. \
                     Когда Ollama снова будет доступна, отправьте /retry.",
                    None,
                )
                .await;
            return;
        }
    };

    let graded = state
        .progress
        .grade(session, user_id, question_id, result.is_correct)
        .unwrap_or(false);
    if !graded {
        return;
    }

    let mut feedback = vec![
        if result.is_correct {
            "✅ <b>ВЕРНО!</b>".to_string()
        } else {
            "❌ <b>НЕВЕРНО!</b>".to_string()
        },
        format!(
            "<b>Эталонный ответ:</b> {}",
            escape_html(&question.correct_answer)
        ),
    ];

    let explanation = question
        .explanation
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if result.explanation.is_empty() {
                None
            } else {
                Some(result.explanation.as_str())
            }
        });
    if let Some(exp) = explanation {
        feedback.push(format!("💡 <b>Пояснение:</b> {}", escape_html(exp)));
    }
    if !result.is_correct && !result.missing_elements.is_empty() {
        let skipped = escape_html(&result.missing_elements.join(", "));
        feedback.push(format!("⚠️ <b>Пропущено в ответе:</b> {skipped}"));
    }

    let _ = state
        .tg
        .send_message(chat_id, &feedback.join("\n"), None)
        .await;
    send_current_question(state, chat_id, user_id, session).await;
}

async fn handle_update(state: &AppState, update: Update) {
    if let Some(callback) = update.callback_query {
        let user = &callback.from;
        info!(
            "Запрос от Telegram ID: {} (@{})",
            user.id,
            user.username.as_deref().unwrap_or("unknown")
        );
        if !state.allowed_users.contains(&user.id) {
            warn!("Доступ запрещен для ID: {}", user.id);
            let _ = state
                .tg
                .answer_callback_query(&callback.id, Some("⛔ Доступ ограничен."), true)
                .await;
            return;
        }
        let _ = state.tg.answer_callback_query(&callback.id, None, false).await;
        if callback.data.as_deref() == Some("review_mistakes") {
            if let Some(msg) = callback.message {
                begin_mistakes(state, msg.chat.id, user.id).await;
            }
        }
        return;
    }

    let Some(message) = update.message else {
        return;
    };
    let Some(user) = message.from else {
        return;
    };

    info!(
        "Запрос от Telegram ID: {} (@{})",
        user.id,
        user.username.as_deref().unwrap_or("unknown")
    );
    if !state.allowed_users.contains(&user.id) {
        warn!("Доступ запрещен для ID: {}", user.id);
        let _ = state
            .tg
            .send_message(
                message.chat.id,
                "⛔ Извините, у вас нет доступа к этому боту.",
                None,
            )
            .await;
        return;
    }

    let Some(text) = message.text else {
        return;
    };
    let chat_id = message.chat.id;
    let user_id = user.id;
    let command = text.split_whitespace().next().unwrap_or("");
    let command_base = command.split('@').next().unwrap_or("");

    match command_base {
        "/start" => {
            let reply = format!(
                "👋 <b>Добро пожаловать в бот-экзаменатор!</b>\n\n\
                 В базе <b>{}</b> вопросов.\n\
                 /exam — новая тренировка\n\
                 /resume — продолжить начатую тренировку\n\
                 /mistakes — повторить ошибки",
                state.question_order.len()
            );
            let _ = state.tg.send_message(chat_id, &reply, None).await;
        }
        "/exam" => match state
            .progress
            .start(chat_id, user_id, state.question_order.clone())
        {
            Ok(session) => send_current_question(state, chat_id, user_id, &session).await,
            Err(e) => error!("Ошибка запуска /exam: {e}"),
        },
        "/mistakes" => begin_mistakes(state, chat_id, user_id).await,
        "/cancel" => {
            let _ = state.progress.cancel(chat_id, user_id);
            let _ = state
                .tg
                .send_message(
                    chat_id,
                    "Тренировка отменена. Для нового запуска используйте /exam.",
                    None,
                )
                .await;
        }
        "/resume" => match state.progress.active(chat_id, user_id) {
            Ok(None) => {
                let _ = state
                    .tg
                    .send_message(
                        chat_id,
                        "Нет активной тренировки. Начните новую через /exam.",
                        None,
                    )
                    .await;
            }
            Ok(Some(session)) if session.pending_answer.is_some() => {
                let _ = state
                    .tg
                    .send_message(
                        chat_id,
                        "Ответ сохранён. Отправьте /retry, чтобы снова его проверить.",
                        None,
                    )
                    .await;
            }
            Ok(Some(session)) => send_current_question(state, chat_id, user_id, &session).await,
            Err(e) => error!("Ошибка /resume: {e}"),
        },
        "/retry" => match state.progress.active(chat_id, user_id) {
            Ok(Some(mut session)) if session.pending_answer.is_some() => {
                grade_pending(state, chat_id, user_id, &mut session).await;
            }
            Ok(_) => {
                let _ = state
                    .tg
                    .send_message(chat_id, "Нет ответа, ожидающего проверки.", None)
                    .await;
            }
            Err(e) => error!("Ошибка /retry: {e}"),
        },
        cmd if cmd.starts_with('/') => {}
        _ => {
            let Ok(Some(mut session)) = state.progress.active(chat_id, user_id) else {
                return;
            };
            if session.position >= session.question_ids.len() {
                send_current_question(state, chat_id, user_id, &session).await;
                return;
            }
            match state.progress.queue_answer(&session, &text) {
                Ok(true) => {
                    session.pending_answer = Some(text);
                    grade_pending(state, chat_id, user_id, &mut session).await;
                }
                Ok(false) => {
                    let _ = state
                        .tg
                        .send_message(
                            chat_id,
                            "Предыдущий ответ уже сохранён. Отправьте /retry, чтобы его проверить.",
                            None,
                        )
                        .await;
                }
                Err(e) => error!("Ошибка сохранения ответа: {e}"),
            }
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let _ = dotenvy::dotenv();

    let bot_token = env::var("BOT_TOKEN").expect("В файле .env отсутствует BOT_TOKEN");
    let ollama_url = env::var("OLLAMA_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string());
    let model_name = env::var("OLLAMA_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL_NAME.to_string());

    let base_dir = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let questions_path = base_dir.join("questions.json");
    let raw_questions = fs::read_to_string(&questions_path)
        .unwrap_or_else(|e| panic!("Не удалось прочитать {}: {e}", questions_path.display()));
    let questions: Vec<Question> =
        serde_json::from_str(&raw_questions).expect("Некорректный формат questions.json");

    info!(
        "Успешно загружено {} вопросов из questions.json",
        questions.len()
    );

    let question_order: Vec<i64> = questions.iter().map(|q| q.id).collect();
    let question_by_id: HashMap<i64, Question> =
        questions.into_iter().map(|q| (q.id, q)).collect();

    let progress = ProgressStore::new(base_dir.join("progress.sqlite3"))
        .expect("Не удалось открыть базу progress.sqlite3");
    let tg = TelegramClient::new(&bot_token).expect("Не удалось инициализировать Telegram client");
    let checker = CheckerConfig::new(ollama_url, model_name)
        .expect("Не удалось инициализировать HTTP client для Ollama");
    let allowed_users = parse_allowed_users();

    if let Err(e) = tg.delete_webhook(true).await {
        warn!("Не удалось удалить вебхук: {e}");
    }

    let state = AppState {
        tg,
        checker,
        progress,
        question_order,
        question_by_id,
        allowed_users,
        mistakes_button: InlineKeyboardMarkup {
            inline_keyboard: vec![vec![InlineKeyboardButton {
                text: "Повторить ошибки".to_string(),
                callback_data: "review_mistakes".to_string(),
            }]],
        },
    };

    info!("Запуск polling Telegram...");
    let mut offset: Option<i64> = None;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Бот успешно остановлен.");
                break;
            }
            updates = state.tg.get_updates(offset, 20) => {
                match updates {
                    Ok(list) => {
                        for update in list {
                            offset = Some(update.update_id + 1);
                            handle_update(&state, update).await;
                        }
                    }
                    Err(e) => {
                        warn!("Ошибка polling Telegram: {e}");
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_real_questions_json_cleanly() {
        let raw = fs::read_to_string("questions.json").expect("questions.json exists");
        let parsed: Vec<Question> = serde_json::from_str(&raw).expect("valid questions.json");
        assert!(!parsed.is_empty());
    }
}
