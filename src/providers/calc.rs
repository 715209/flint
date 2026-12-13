use std::time::{Duration, Instant};

use iced::widget::svg;

use super::{Action, Context, Effect, Icon, Item, Provider};

const EVAL_TIMEOUT: Duration = Duration::from_millis(20);
const COPY_EQUATION: &str = "copy-equation";
const OPERATORS: [char; 12] = ['+', '-', '−', '*', '/', '^', '%', '(', ')', '!', '×', '÷'];

#[derive(Default)]
pub struct Calculator {
    last: Option<(String, Option<String>)>,
}

impl Calculator {
    pub fn new() -> Self {
        Self::default()
    }
}

struct Timeout {
    deadline: Instant,
}

impl Timeout {
    fn new(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
        }
    }
}

impl fend_core::Interrupt for Timeout {
    fn should_interrupt(&self) -> bool {
        Instant::now() >= self.deadline
    }
}

impl Provider for Calculator {
    fn name(&self) -> &str {
        "calculator"
    }

    fn learns(&self) -> bool {
        false
    }

    fn search(&mut self, query: &str, _cx: &Context) -> Vec<Item> {
        let query = query.trim();
        let raw = match &self.last {
            Some((prev, cached)) if prev == query => cached.clone(),
            _ => {
                let evaluated = evaluate(query);
                self.last = Some((query.to_owned(), evaluated.clone()));
                evaluated
            }
        };
        let Some(raw) = raw else {
            return Vec::new();
        };

        vec![Item {
            key: raw.clone(),
            title: format_result(&raw),
            highlight: Vec::new(),
            detail: format!("= {query}"),
            kind: "Calculator",
            actions: vec![
                Action::new("default", "Copy result"),
                Action::new(COPY_EQUATION, "Copy expression = result"),
            ],
            enter: false,
            icon: Icon::Symbol(svg::Handle::from_memory(
                include_bytes!("../../assets/icons/calc.svg").as_slice(),
            )),
            preview: None,
            score: f32::MAX,
        }]
    }

    fn activate(&mut self, key: &str, action: &str, _cx: &Context) -> Effect {
        let text = match &self.last {
            Some((expression, Some(raw))) if action == COPY_EQUATION && raw == key => {
                equation(expression, raw)
            }
            _ => key.to_owned(),
        };
        crate::clipboard::copy_text(text, false);
        Effect::Hide
    }
}

/// What was typed and what it came to, as one line.
fn equation(expression: &str, raw: &str) -> String {
    format!("{} = {raw}", expression.trim())
}

fn is_plausible_math(query: &str) -> bool {
    let query = query.trim();
    if !query.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    let has_operator = query.chars().any(|c| OPERATORS.contains(&c));
    let has_conversion = query.split_whitespace().any(|word| {
        word.eq_ignore_ascii_case("to")
            || word.eq_ignore_ascii_case("in")
            || word.eq_ignore_ascii_case("as")
    });
    has_operator || has_conversion
}

fn evaluate(query: &str) -> Option<String> {
    let query = query.trim();
    if !is_plausible_math(query) {
        return None;
    }
    let expr = query.replace('−', "-");
    let mut ctx = fend_core::Context::new();
    let timeout = Timeout::new(EVAL_TIMEOUT);
    let result = fend_core::evaluate_with_interrupt(&expr, &mut ctx, &timeout).ok()?;
    if result.output_is_empty() {
        return None;
    }
    let raw = result.get_main_result().trim();
    if raw.is_empty() || raw.contains(|c: char| c.is_control()) || raw == query || raw == expr {
        return None;
    }
    Some(raw.to_owned())
}

fn format_result(raw: &str) -> String {
    let (sign, rest) = match raw.as_bytes().first() {
        Some(b'-') => ("-", &raw[1..]),
        Some(b'+') => ("+", &raw[1..]),
        _ => ("", raw),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    if int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || frac_part.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
    {
        return raw.to_owned();
    }
    if int_part.len() <= 3 {
        return raw.to_owned();
    }

    let mut out = String::with_capacity(raw.len() + int_part.len() / 3);
    out.push_str(sign);
    for (i, ch) in int_part.bytes().enumerate() {
        if i > 0 && (int_part.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch as char);
    }
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::{App, AppIndex};
    use crate::config::Config;
    use crate::history::History;
    use crate::results::{Target, rank};

    fn test_cx(config: &Config) -> Context<'_> {
        Context {
            config,
            compositor: None,
        }
    }

    #[test]
    fn the_equation_is_the_expression_and_its_unformatted_result() {
        assert_eq!(equation(" 2*600 ", "1200"), "2*600 = 1200");
    }

    #[test]
    fn plausibility_filter() {
        assert!(!is_plausible_math(""));
        assert!(!is_plausible_math("firefox"));
        assert!(!is_plausible_math("42"));
        assert!(!is_plausible_math("123456"));
        assert!(!is_plausible_math("pi to deg"));

        assert!(is_plausible_math("1+1"));
        assert!(is_plausible_math("2 − 1"));
        assert!(is_plausible_math("1920*1.5+84"));
        assert!(is_plausible_math("5 ft to cm"));
        assert!(is_plausible_math("5 ft as cm"));
        assert!(is_plausible_math("100 km in miles"));
        assert!(is_plausible_math("0xff to decimal"));
        assert!(is_plausible_math("2^10"));
        assert!(is_plausible_math("20% of 150"));
    }

    #[test]
    fn formats_plain_numbers_with_thousands_separators() {
        assert_eq!(format_result("0"), "0");
        assert_eq!(format_result("42"), "42");
        assert_eq!(format_result("999"), "999");
        assert_eq!(format_result("1000"), "1,000");
        assert_eq!(format_result("2964"), "2,964");
        assert_eq!(format_result("-2964"), "-2,964");
        assert_eq!(format_result("1234567.5"), "1,234,567.5");
        assert_eq!(format_result("-1234567.5"), "-1,234,567.5");
        assert_eq!(format_result("0.123456"), "0.123456");

        // Non-plain outputs stay untouched.
        assert_eq!(format_result("152.4 cm"), "152.4 cm");
        assert_eq!(format_result("0xff"), "0xff");
        assert_eq!(format_result("approx. 3333.33"), "approx. 3333.33");
    }

    #[test]
    fn evaluates_supported_expressions_and_ignores_echoes() {
        assert_eq!(evaluate("1+1").as_deref(), Some("2"));
        assert_eq!(evaluate("2 − 1").as_deref(), Some("1"));
        assert_eq!(evaluate("1e−3").as_deref(), Some("0.001"));
        assert_eq!(evaluate("1920*1.5+84").as_deref(), Some("2964"));
        assert_eq!(evaluate("2^10").as_deref(), Some("1024"));
        assert_eq!(evaluate("0xff to decimal").as_deref(), Some("255"));
        assert_eq!(evaluate("5 ft to cm").as_deref(), Some("152.4 cm"));
        assert_eq!(evaluate("5 ft as cm").as_deref(), Some("152.4 cm"));
        assert_eq!(evaluate("20% of 150").as_deref(), Some("30"));

        assert_eq!(evaluate("firefox"), None);
        assert_eq!(evaluate("42"), None);
        assert_eq!(evaluate("-42"), None);
        assert_eq!(evaluate("−42"), None);
        assert_eq!(evaluate("100 usd to eur"), None);
    }

    #[test]
    fn valid_expression_yields_one_pinned_row_above_apps() {
        let config = Config::default();
        let cx = test_cx(&config);
        let mut calc = Calculator::new();

        let items = calc.search("1920*1.5+84", &cx);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "2,964");
        assert_eq!(items[0].key, "2964");
        assert_eq!(items[0].detail, "= 1920*1.5+84");
        assert_eq!(items[0].kind, "Calculator");
        assert_eq!(items[0].actions[0].label, "Copy result");
        assert_eq!(items[0].score, f32::MAX);

        assert!(calc.search("firefox", &cx).is_empty());
        assert!(calc.search("42", &cx).is_empty());

        // Even when an app matches the query string, the calculator row stays on top.
        let index = AppIndex {
            apps: vec![App {
                id: "one-plus-one".into(),
                name: "1+1".into(),
                generic_name: None,
                comment: None,
                keywords: Vec::new(),
                wm_class: None,
                path: None,
                icon: None,
                exec: vec!["true".into()],
                terminal: false,
                ..App::default()
            }],
            ..AppIndex::default()
        };
        let mut providers: Vec<Box<dyn Provider>> = vec![Box::new(Calculator::new())];
        let rows = rank(
            "1+1",
            &index,
            &[],
            &History::default(),
            &crate::usage::Usage::default(),
            &mut providers,
            &cx,
        );
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].kind, "Text");
        assert_eq!(rows[0].title, "2");
        assert_eq!(rows[0].kind, "Calculator");
        assert!(matches!(
            &rows[0].target,
            Target::Provider { provider: 0, key } if key == "2"
        ));
    }

    #[test]
    fn pathological_expression_respects_timeout() {
        let start = Instant::now();
        let _ = evaluate("9^9^9");
        assert!(start.elapsed() < Duration::from_millis(250));
    }
}
