# Тренажёр к экзамену в Telegram (Rust)

**Тренируйся на экзаменационных вопросах, разбирай ответы и повторяй ошибки — теперь на Rust.**

[![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![SQLite](https://img.shields.io/badge/SQLite-bundled-003B57?logo=sqlite&logoColor=white)](https://www.sqlite.org/)

Порт на Rust форка [@DatskiDa](https://github.com/Little-hackathons/Local-LLM-Telegram-Bot-xam-preparation) (оригинальный проект — [@nogcoJlHyx](https://github.com/nogcoJlHyx/Local-LLM-Telegram-Bot-xam-preparation)). Полностью совместим с базой вопросов `questions.json` и базой прогресса `progress.sqlite3` из Python-версии.

## Как проходит тренировка

1. Бот отправляет вопрос из экзаменационного банка `questions.json`.
2. Одиночный/множественный выбор и простые числовые ответы проверяются локально по правилам без вызова модели. Развёрнутые ответы оцениваются через локальную LLM (Ollama).
3. После ответа бот показывает результат, эталон и пояснение. В конце сессии считает итоговый балл и предлагает повторить ошибки.
4. Если Ollama недоступна, ответ сохраняется в SQLite и проверяется позже командой `/retry` без потери балла.

![Диалог с ботом во время подготовки к экзамену](assets/demo.png)

## Запуск

Понадобятся [Rust](https://rustup.rs/), установленный [Ollama](https://ollama.com/) и токен Telegram-бота от [@BotFather](https://t.me/BotFather).

```powershell
git clone https://github.com/Little-hackathons/Local-LLM-Telegram-Bot-xam-preparation-rust.git
cd Local-LLM-Telegram-Bot-xam-preparation-rust
Copy-Item .env.example .env
```

1. Укажи `BOT_TOKEN` и свой числовой Telegram ID в `ALLOWED_USERS` в файле `.env` (можно несколько ID через запятую).
2. Запусти Ollama и скачай модель: `ollama pull qwen2.5:1.5b`.
3. Собери и запусти бота:

```powershell
cargo run --release
```

### Команды бота

| Команда | Действие |
| --- | --- |
| `/start` | Открывает приветствие |
| `/exam` | Начинает новую тренировку |
| `/cancel` | Отменяет текущую сессию |
| `/resume` | Продолжает тренировку с текущего вопроса |
| `/mistakes` | Запускает тренировку по вопросам с ошибками |
| `/retry` | Повторно проверяет сохранённый ответ |

### Тесты

```powershell
cargo test
```

Тесты проверяют хранение прогресса в SQLite, парсинг `questions.json`, быстрые проверки ответов и разбор JSON-ответов Ollama — без подключения к Telegram и без запущенной модели.

## Структура проекта

| Файл | Назначение |
| --- | --- |
| [src/main.rs](src/main.rs) | Команды Telegram, контроль доступа по ID, цикл long-polling |
| [src/checker.rs](src/checker.rs) | Локальные проверки ответов и запросы в Ollama |
| [src/progress.rs](src/progress.rs) | Сессии, попытки и список ошибок в SQLite (`rusqlite`) |
| [src/telegram.rs](src/telegram.rs) | Асинхронный клиент Telegram Bot API (`reqwest` + `rustls`) |
| [questions.json](questions.json) | Банк вопросов, эталоны и пояснения |
