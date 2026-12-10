//! Python-semantics helpers over `serde_json::Value` (truthiness, `int()`, `str()`, `x or default`).

use serde_json::Value;

/// Python truthiness.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `d.get(key)` returning `Some` only when present and truthy (`d.get(key) or ...`).
pub fn get_truthy<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).filter(|x| truthy(x))
}

/// Python `int(x)` for JSON values: ints, floats (truncated), bools, decimal strings.
pub fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)).or_else(|| {
            n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)
        }),
        Value::String(s) => s.trim().replace('_', "").parse::<i64>().ok(),
        _ => None,
    }
}

/// Python `str(x)` for JSON values.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(f) = n.as_f64().filter(|_| n.is_f64()) {
                if f.fract() == 0.0 && f.abs() < 1e16 {
                    format!("{f:.1}")
                } else {
                    format!("{f}")
                }
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// `str(d.get(key) or default)`.
pub fn str_or(v: &Value, key: &str, default: &str) -> String {
    get_truthy(v, key).map(py_str).unwrap_or_else(|| default.to_string())
}

/// `int(d.get(key) or default)` — returns `None` when the value is truthy but not int-convertible
/// (Python would raise).
pub fn int_or(v: &Value, key: &str, default: i64) -> Option<i64> {
    match get_truthy(v, key) {
        Some(x) => py_int(x),
        None => Some(default),
    }
}

/// `bool(d.get(key, default))`.
pub fn bool_or(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).map(truthy).unwrap_or(default)
}

/// Python `round(x, n)` (half-away-from-zero is close enough for display metrics).
pub fn round_to(x: f64, n: i32) -> f64 {
    let p = 10f64.powi(n);
    (x * p).round() / p
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn conversions() {
        assert_eq!(py_int(&json!("42")), Some(42));
        assert_eq!(py_int(&json!(4.9)), Some(4));
        assert_eq!(py_int(&json!("x")), None);
        assert_eq!(py_str(&json!(12)), "12");
        assert!(!truthy(&json!("")));
        assert_eq!(str_or(&json!({"a": ""}), "a", "d"), "d");
        assert_eq!(int_or(&json!({"a": null}), "a", 7), Some(7));
    }
}
