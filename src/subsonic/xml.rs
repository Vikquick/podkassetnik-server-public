//! Ответ в XML — так по умолчанию говорит Subsonic, и так его читают приложения вроде Amperfy.
//!
//! Сервер собирает ответы в JSON по правилам Subsonic, а XML получается из него механически:
//! - простые поля объекта — атрибуты;
//! - поле `value` — текст элемента (тексты песен, строки синхронного текста);
//! - объект — вложенный элемент с именем поля;
//! - список — повтор элемента с именем поля (у простых значений — текстом).
//!
//! Пустой список не даёт ни одного элемента; `null` пропускается.

use serde_json::{Map, Value};

const NAMESPACE: &str = "http://subsonic.org/restapi";

/// Весь документ из ответа вида `{"subsonic-response": {...}}`.
pub fn document(response: &Value) -> String {
    let mut out = String::from(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let root = response
        .get("subsonic-response")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut root = root;
    root.insert("xmlns".into(), NAMESPACE.into());
    element(&mut out, "subsonic-response", &root);
    out
}

fn element(out: &mut String, name: &str, fields: &Map<String, Value>) {
    out.push('<');
    out.push_str(name);
    for (key, value) in fields {
        if key == "value" {
            continue;
        }
        if let Some(text) = scalar(value) {
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            escape(out, &text, true);
            out.push('"');
        }
    }
    let text = fields.get("value").and_then(scalar);
    let has_children = fields.iter().any(|(_, v)| {
        matches!(v, Value::Object(_)) || matches!(v, Value::Array(a) if !a.is_empty())
    });
    if text.is_none() && !has_children {
        out.push_str("/>");
        return;
    }
    out.push('>');
    if let Some(text) = text {
        escape(out, &text, false);
    }
    for (key, value) in fields {
        match value {
            Value::Object(child) => element(out, key, child),
            Value::Array(items) => {
                for item in items {
                    match item {
                        Value::Object(child) => element(out, key, child),
                        other => {
                            if let Some(text) = scalar(other) {
                                out.push('<');
                                out.push_str(key);
                                out.push('>');
                                escape(out, &text, false);
                                out.push_str("</");
                                out.push_str(key);
                                out.push('>');
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out.push_str("</");
    out.push_str(name);
    out.push('>');
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Экранирование для XML 1.0; управляющие знаки, которых в XML быть не может, выбрасываются.
fn escape(out: &mut String, text: &str, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\n' if attribute => out.push_str("&#10;"),
            '\r' if attribute => out.push_str("&#13;"),
            '\t' if attribute => out.push_str("&#9;"),
            '\n' | '\r' | '\t' => out.push(c),
            c if (c as u32) < 0x20 || c == '\u{FFFE}' || c == '\u{FFFF}' => {}
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn attributes_children_lists_and_text() {
        let response = json!({ "subsonic-response": {
            "status": "ok", "version": "1.16.1", "openSubsonic": true,
            "album": {
                "id": "a1", "name": "Rock & \"Roll\" <live>", "year": 1999, "starred": null,
                "song": [ { "id": "t1", "duration": 67, "isDir": false } ],
                "genres": [ { "name": "Rock" } ],
                "moods": [ "calm" ],
                "discTitles": []
            }
        }});
        let xml = document(&response);
        assert_eq!(
            xml,
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<subsonic-response openSubsonic="true" status="ok" version="1.16.1" xmlns="http://subsonic.org/restapi">"#,
                r#"<album id="a1" name="Rock &amp; &quot;Roll&quot; &lt;live&gt;" year="1999">"#,
                r#"<genres name="Rock"/>"#,
                r#"<moods>calm</moods>"#,
                r#"<song duration="67" id="t1" isDir="false"/>"#,
                r#"</album></subsonic-response>"#
            )
        );
    }

    #[test]
    fn value_is_text_and_control_characters_are_dropped() {
        let response = json!({ "subsonic-response": {
            "status": "ok",
            "lyrics": { "artist": "A", "value": "строка 1\nстрока\u{1} 2" },
            "lyricsList": { "structuredLyrics": [
                { "lang": "xxx", "synced": true, "line": [ { "start": 0, "value": "Привет" } ] }
            ]}
        }});
        let xml = document(&response);
        assert!(xml.contains(r#"<lyrics artist="A">строка 1"#), "{xml}");
        assert!(xml.contains("строка 2</lyrics>"), "{xml}");
        assert!(
            xml.contains(r#"<structuredLyrics lang="xxx" synced="true"><line start="0">Привет</line></structuredLyrics>"#),
            "{xml}"
        );
    }

    #[test]
    fn ping_and_error_are_empty_elements() {
        let xml = document(&json!({ "subsonic-response": {
            "status": "failed", "error": { "code": 40, "message": "Неверно" }
        }}));
        assert!(
            xml.ends_with(r#"<error code="40" message="Неверно"/></subsonic-response>"#),
            "{xml}"
        );
        let xml = document(&json!({ "subsonic-response": { "status": "ok" } }));
        assert!(
            xml.ends_with(
                r#"<subsonic-response status="ok" xmlns="http://subsonic.org/restapi"/>"#
            ),
            "{xml}"
        );
    }
}
