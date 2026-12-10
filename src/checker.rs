use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::time::Duration;
use thiserror::Error;
use tracing::warn;

pub const DEFAULT_OLLAMA_URL: &str = "http://127.0.0.1:11434/api/chat";
pub const DEFAULT_MODEL_NAME: &str = "qwen2.5:1.5b";

#[derive(Debug, Error)]
#[error("Ollama did not return a usable grade: {0}")]
pub struct VerificationUnavailable(pub String);

#[derive(Debug, Clone)]
pub struct CheckerConfig {
    pub ollama_url: String,
    pub model_name: String,
    pub client: Client,
}

impl CheckerConfig {
    pub fn new(ollama_url: String, model_name: String) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            ollama_url,
            model_name,
            client,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GradeResult {
    pub is_correct: bool,
    pub score: f64,
    pub missing_elements: Vec<String>,
    pub explanation: String,
}

static PUNCT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"[.,;:!?()\[\]{}"'«»]"#).expect("valid punct regex"));
static WS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s+").expect("valid ws regex"));
static CODE_FENCE_START_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^```[a-zA-Z]*\s*").expect("valid fence start regex"));
static CODE_FENCE_END_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\s*```$").expect("valid fence end regex"));
static JSON_OBJECT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)\{.*\}").expect("valid json obj regex"));
static DIGIT_SPACE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(\d)[\s\u{00a0}]+(\d)").expect("valid digit space regex"));
static PERIOD_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"\bв\s+день\b",
        r"\bза\s+день\b",
        r"\bкаждый\s+день\b",
        r"\bежедневно\b",
        r"\bсутк",
        r"\bдн(?:я|ей|е|ём|ем)\b",
        r"\bв\s+сутки\b",
        r"\bза\s+сутки\b",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("valid period regex"))
    .collect()
});

pub fn normalize_text(text: &str) -> String {
    let lowered = text.to_lowercase().trim().replace('ё', "е");
    let no_punct = PUNCT_RE.replace_all(&lowered, " ");
    WS_RE.replace_all(&no_punct, " ").trim().to_string()
}

pub fn parse_json_response(text: &str) -> Result<Map<String, Value>, String> {
    let mut trimmed = text.trim().to_string();
    if trimmed.starts_with("```") {
        trimmed = CODE_FENCE_START_RE.replace(&trimmed, "").into_owned();
        trimmed = CODE_FENCE_END_RE.replace(&trimmed, "").into_owned();
    }
    let parsed: Value = match serde_json::from_str(&trimmed) {
        Ok(val) => val,
        Err(_) => {
            let found = JSON_OBJECT_RE
                .find(&trimmed)
                .ok_or_else(|| "Модель не вернула корректный JSON".to_string())?;
            serde_json::from_str(found.as_str()).map_err(|e| e.to_string())?
        }
    };
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("Ответ модели должен быть JSON-объектом".to_string()),
    }
}

/// Извлекает числа, склеивая разрядные пробелы (например, "147 200") и приводя запятые к точкам.
pub fn extract_numbers(text: &str) -> Vec<String> {
    let mut normalized = text.replace(',', ".");
    loop {
        let next = DIGIT_SPACE_RE.replace_all(&normalized, "$1$2").into_owned();
        if next == normalized {
            break;
        }
        normalized = next;
    }
    let chars: Vec<char> = normalized.chars().collect();
    let mut numbers = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        let prev_is_word_or_dot = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_' || chars[i - 1] == '.');
        if !prev_is_word_or_dot {
            let mut j = i;
            if chars[j] == '-' && j + 1 < chars.len() && chars[j + 1].is_ascii_digit() {
                j += 1;
            }
            let digit_start = j;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > digit_start {
                if j + 1 < chars.len() && chars[j] == '.' && chars[j + 1].is_ascii_digit() {
                    j += 1;
                    while j < chars.len() && chars[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                numbers.push(chars[i..j].iter().collect());
                i = j;
                continue;
            }
        }
        i += 1;
    }

    numbers
}

pub fn numeric_answer_match(user_answer: &str, correct_answer: &str) -> bool {
    let expected = extract_numbers(correct_answer);
    let actual = extract_numbers(user_answer);
    if expected.is_empty() {
        return false;
    }
    if expected.len() == 1 {
        return actual.contains(&expected[0]);
    }
    actual.len() >= expected.len() && actual[..expected.len()] == expected[..]
}

pub fn has_period(text: &str) -> bool {
    let normalized = normalize_text(text);
    PERIOD_PATTERNS.iter().any(|re| re.is_match(&normalized))
}

fn value_as_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn string_list(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(value_as_string).collect())
        .unwrap_or_default()
}

pub fn fast_semantic_checks(
    user_answer: &str,
    correct_answer: &str,
    required: &Map<String, Value>,
) -> Option<GradeResult> {
    let answer = normalize_text(user_answer);
    let expected = normalize_text(correct_answer);

    if let Some(amount_val) = required.get("amount").filter(|v| !v.is_null()) {
        let amount_str = value_as_string(amount_val);
        let amount_ok = numeric_answer_match(user_answer, &amount_str);
        let verdicts = string_list(required, "verdict");
        let verdict_ok =
            verdicts.is_empty() || verdicts.iter().any(|v| answer.contains(&normalize_text(v)));
        let currencies = string_list(required, "currency");
        let currency_ok = currencies.is_empty()
            || currencies.iter().any(|c| answer.contains(&normalize_text(c)));
        let correct = amount_ok && verdict_ok && currency_ok;
        let mut missing = Vec::new();
        if !amount_ok {
            missing.push(format!("сумма {amount_str}"));
        }
        if !verdict_ok {
            missing.push("указание, что расчёт неверен".to_string());
        }
        if !currency_ok {
            missing.push("валюта".to_string());
        }
        return Some(GradeResult {
            is_correct: correct,
            score: if correct { 1.0 } else { 0.0 },
            missing_elements: missing,
            explanation: if correct {
                "Числовая сумма и необходимые пояснения проверены по эталону.".to_string()
            } else {
                "Проверьте сумму и обязательные элементы ответа.".to_string()
            },
        });
    }

    if ["range", "amount_unit", "mass", "mass_unit", "period"]
        .iter()
        .any(|k| required.contains_key(*k))
    {
        let mut required_values = Vec::new();
        if let Some(range_obj) = required.get("range").and_then(Value::as_object) {
            if range_obj.get("kind").and_then(Value::as_str) == Some("allowed_values") {
                if let Some(min_v) = range_obj.get("min") {
                    required_values.push(value_as_string(min_v));
                }
                if let Some(max_v) = range_obj.get("max") {
                    required_values.push(value_as_string(max_v));
                }
            }
        }
        let required_mass = required
            .get("mass")
            .filter(|v| !v.is_null())
            .map(value_as_string);
        if let Some(ref mass_str) = required_mass {
            required_values.push(mass_str.clone());
        }

        let mut range_ok = true;
        if !required_values.is_empty() {
            let allowed_rates = if required_values.len() >= 2 {
                &required_values[..2]
            } else {
                &required_values[..]
            };
            let answer_numbers = extract_numbers(user_answer);
            range_ok = allowed_rates.iter().any(|v| answer_numbers.contains(v));
            if let Some(ref mass_str) = required_mass {
                range_ok = range_ok && answer_numbers.contains(mass_str);
            }
        }

        let mut units = string_list(required, "amount_unit");
        units.extend(string_list(required, "mass_unit"));
        let units_ok = units.is_empty() || units.iter().any(|u| answer.contains(&normalize_text(u)));
        let periods = string_list(required, "period");
        let period_ok = periods.is_empty() || has_period(user_answer);
        let correct = range_ok && units_ok && period_ok;

        let mut missing = Vec::new();
        if !range_ok {
            missing.push("правильная ставка/величина".to_string());
        }
        if !units_ok {
            missing.push("единица измерения".to_string());
        }
        if !period_ok {
            missing.push("период хранения (например, «за каждый день»)".to_string());
        }
        return Some(GradeResult {
            is_correct: correct,
            score: if correct { 1.0 } else { 0.0 },
            missing_elements: missing,
            explanation: if correct {
                "Проверены ставка, единицы измерения и период.".to_string()
            } else {
                "Ответ неполный: проверьте указанные обязательные элементы.".to_string()
            },
        });
    }

    let expected_numbers = extract_numbers(correct_answer);
    if expected_numbers.len() == 1 && correct_answer.chars().count() < 100 {
        let correct = numeric_answer_match(user_answer, correct_answer);
        return Some(GradeResult {
            is_correct: correct,
            score: if correct { 1.0 } else { 0.0 },
            missing_elements: if correct {
                Vec::new()
            } else {
                vec![format!("правильное значение {}", expected_numbers[0])]
            },
            explanation: if correct {
                "Числовой ответ совпадает с эталоном.".to_string()
            } else {
                "Числовое значение отличается от эталона.".to_string()
            },
        });
    }

    if answer == expected {
        return Some(GradeResult {
            is_correct: true,
            score: 1.0,
            missing_elements: Vec::new(),
            explanation: "Ответ совпадает с эталоном.".to_string(),
        });
    }

    None
}

pub fn check_choice_answer(
    user_answer: &str,
    correct_answer: &str,
    required: &Map<String, Value>,
) -> bool {
    let user = normalize_text(user_answer);
    let mut allowed = string_list(required, "allowed_answers");
    if allowed.is_empty() {
        allowed.push(correct_answer.to_string());
    }
    for item in &allowed {
        let candidate = normalize_text(item);
        if user == candidate || (candidate.chars().count() > 1 && user.contains(&candidate)) {
            return true;
        }
    }
    user == normalize_text(correct_answer)
}

pub fn check_multiple_answer(
    user_answer: &str,
    correct_answer: &str,
    required: &Map<String, Value>,
) -> bool {
    fn tokens(value: &str) -> HashSet<String> {
        normalize_text(value)
            .replace([',', ';'], " ")
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect()
    }

    let mut allowed = string_list(required, "allowed_answers");
    if allowed.is_empty() {
        allowed.push(correct_answer.to_string());
    }
    let user_tokens = tokens(user_answer);
    allowed.iter().any(|item| tokens(item) == user_tokens)
}

pub fn numeric_guard(
    mut result: GradeResult,
    user_answer: &str,
    required: &Map<String, Value>,
) -> GradeResult {
    let answer = normalize_text(user_answer);
    let nums = extract_numbers(user_answer);

    if let Some(amount_val) = required.get("amount").filter(|v| !v.is_null()) {
        let amount_str = value_as_string(amount_val);
        if !nums.contains(&amount_str) {
            result.is_correct = false;
            result.score = 0.0;
            result.missing_elements.push(format!("сумма {amount_str}"));
        }
    }

    if let Some(mass_val) = required.get("mass").filter(|v| !v.is_null()) {
        let mass_str = value_as_string(mass_val);
        if !nums.contains(&mass_str) {
            result.is_correct = false;
            result.score = 0.0;
            result.missing_elements.push(format!("масса {mass_str}"));
        }
    }

    let units = string_list(required, "mass_unit");
    if !units.is_empty() && !units.iter().any(|u| answer.contains(&normalize_text(u))) {
        result.is_correct = false;
        result.score = 0.0;
        result.missing_elements.push("единица массы".to_string());
    }

    let periods = string_list(required, "period");
    if !periods.is_empty() && !has_period(user_answer) {
        result.is_correct = false;
        result.score = 0.0;
        result.missing_elements.push("период хранения".to_string());
    }

    result
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[derive(Deserialize)]
struct OllamaResponse {
    message: OllamaMessage,
}

#[derive(Deserialize)]
struct OllamaMessage {
    content: String,
}

pub fn parse_ollama_grade(content: &str) -> Result<GradeResult, VerificationUnavailable> {
    let result = parse_json_response(content).map_err(VerificationUnavailable)?;

    let explicit_correct = result.get("is_correct").and_then(Value::as_bool);
    let raw_score = match result.get("score") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s.parse::<f64>().ok(),
        None => explicit_correct.map(|b| if b { 1.0 } else { 0.0 }),
        _ => None,
    };

    let raw_score = raw_score
        .filter(|s| s.is_finite())
        .ok_or_else(|| VerificationUnavailable("The model response does not contain a valid grade".to_string()))?;

    let score = raw_score.clamp(0.0, 1.0);
    let is_correct = explicit_correct.unwrap_or(score >= 0.7);
    let missing_elements = result
        .get("missing_elements")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(value_as_string).collect())
        .unwrap_or_default();
    let explanation = result
        .get("explanation")
        .map(value_as_string)
        .map(|s| truncate_chars(&s, 500))
        .unwrap_or_default();

    Ok(GradeResult {
        is_correct,
        score,
        missing_elements,
        explanation,
    })
}

pub async fn send_to_ollama(
    config: &CheckerConfig,
    question: &str,
    correct_answer: &str,
    user_answer: &str,
    required_elements: &Map<String, Value>,
) -> Result<GradeResult, VerificationUnavailable> {
    let required_json =
        serde_json::to_string(required_elements).unwrap_or_else(|_| "{}".to_string());
    let prompt = format!(
        "Оцени, верен ли ответ по смыслу. Не требуй дословного совпадения. \
         Сверь факты и числа с эталоном. Верни только JSON вида \
         {{\"is_correct\":true,\"score\":1,\"missing_elements\":[],\"explanation\":\"кратко\"}}.\n\
         Вопрос: {}\n\
         Эталон: {}\n\
         Обязательные элементы: {}\n\
         Ответ: {}",
        truncate_chars(question, 1800),
        truncate_chars(correct_answer, 1200),
        truncate_chars(&required_json, 1000),
        truncate_chars(user_answer, 1200),
    );

    let payload = json!({
        "model": config.model_name,
        "stream": false,
        "format": "json",
        "keep_alive": "10m",
        "options": { "temperature": 0, "num_predict": 64, "num_ctx": 1024, "num_thread": 4 },
        "messages": [
            { "role": "system", "content": "Ты объективный проверяющий. Верни только корректный JSON." },
            { "role": "user", "content": prompt }
        ]
    });

    let response = config
        .client
        .post(&config.ollama_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            warn!("Ошибка проверки через Ollama: {e}");
            VerificationUnavailable(e.to_string())
        })?
        .error_for_status()
        .map_err(|e| {
            warn!("Ollama вернула ошибку статуса: {e}");
            VerificationUnavailable(e.to_string())
        })?;

    let parsed: OllamaResponse = response.json().await.map_err(|e| {
        warn!("Не удалось разобрать ответ Ollama: {e}");
        VerificationUnavailable(e.to_string())
    })?;

    parse_ollama_grade(&parsed.message.content)
}

pub async fn check_answer(
    config: &CheckerConfig,
    question: &str,
    correct_answer: &str,
    user_answer: &str,
    question_type: &str,
    required_elements: &Map<String, Value>,
) -> Result<GradeResult, VerificationUnavailable> {
    if question_type == "single_choice" {
        let correct = check_choice_answer(user_answer, correct_answer, required_elements);
        return Ok(GradeResult {
            is_correct: correct,
            score: if correct { 1.0 } else { 0.0 },
            missing_elements: if correct {
                Vec::new()
            } else {
                vec!["неверно выбран вариант".to_string()]
            },
            explanation: if correct {
                "Ответ совпадает с эталоном.".to_string()
            } else {
                "Выбран неверный вариант.".to_string()
            },
        });
    }

    if question_type == "multiple_choice" {
        let correct = check_multiple_answer(user_answer, correct_answer, required_elements);
        return Ok(GradeResult {
            is_correct: correct,
            score: if correct { 1.0 } else { 0.0 },
            missing_elements: if correct {
                Vec::new()
            } else {
                vec!["неполный или неверный набор вариантов".to_string()]
            },
            explanation: if correct {
                "Набор вариантов совпадает с эталоном.".to_string()
            } else {
                "Набор вариантов отличается от эталона.".to_string()
            },
        });
    }

    if let Some(fast) = fast_semantic_checks(user_answer, correct_answer, required_elements) {
        return Ok(fast);
    }

    let result = send_to_ollama(config, question, correct_answer, user_answer, required_elements).await?;
    Ok(numeric_guard(result, user_answer, required_elements))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_without_grade_is_retryable() {
        assert!(parse_ollama_grade("{}").is_err());
        assert!(parse_ollama_grade("not json").is_err());
    }

    #[test]
    fn valid_ollama_json_parses_with_code_fences() {
        let raw = "```json\n{\"is_correct\": true, \"score\": 0.9, \"missing_elements\": [], \"explanation\": \"ok\"}\n```";
        let grade = parse_ollama_grade(raw).unwrap();
        assert!(grade.is_correct);
        assert!((grade.score - 0.9).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn fast_checks_work_without_ollama() {
        let cfg = CheckerConfig::new(
            "http://127.0.0.1:1/unreachable".to_string(),
            DEFAULT_MODEL_NAME.to_string(),
        )
        .unwrap();
        let res = check_answer(&cfg, "вопрос", "2", "1", "single_choice", &Map::new())
            .await
            .unwrap();
        assert!(!res.is_correct);
    }

    #[test]
    fn numeric_and_amount_fast_checks_match_python_behavior() {
        let mut req = Map::new();
        req.insert("amount".to_string(), json!(147200));
        req.insert("verdict".to_string(), json!(["неверно", "ошибка"]));
        req.insert("currency".to_string(), json!(["руб", "рублей"]));

        let ok = fast_semantic_checks("Неверно, сумма 147 200 рублей", "147200", &req).unwrap();
        assert!(ok.is_correct);

        let bad = fast_semantic_checks("Верно, 121600 руб", "147200", &req).unwrap();
        assert!(!bad.is_correct);
        assert_eq!(bad.missing_elements.len(), 2);
    }

    #[test]
    fn extracts_numbers_with_spaces_and_commas() {
        assert_eq!(extract_numbers("147 200,5 руб"), vec!["147200.5"]);
        assert_eq!(extract_numbers("от 1 до 2 руб."), vec!["1", "2"]);
    }
}
