//! The `branding` format: a pure function over a computed-style dump.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// Build the `branding` object from a computed-style dump produced by the browser engine.
///
/// # Dump schema (input)
///
/// Every field is optional; wrong types are ignored, never a panic.
///
/// ```json
/// {
///   "colors":     [{"value": "#rrggbb" | "rgb(r, g, b)" | "rgba(r, g, b, a)",
///                   "property": "color" | "background-color" | "border-color",
///                   "count": 12}],
///   "fonts":      [{"family": "Inter, sans-serif", "count": 40}],
///   "fontSizes":  [{"px": 16, "count": 30}],
///   "spacing":    [{"px": 8, "count": 25}],
///   "buttons":    [{"background": "#..", "color": "#..", "borderRadius": "4px",
///                   "fontFamily": ".."}],
///   "logo":       {"src": "https://..", "alt": ".."} | null,
///   "favicon":    "https://.." | null,
///   "colorScheme": "light" | "dark" | null
/// }
/// ```
///
/// A missing `count` counts as 1. Colors with alpha 0 (`transparent`) are ignored.
///
/// # Output
///
/// ```json
/// {
///   "colorScheme": "light" | "dark" | null,
///   "colors": {"primary", "secondary", "accent", "background", "textPrimary"},
///   "fonts": [{"family": "Inter"}],
///   "typography": {"fontFamilies": {"primary": "Inter"},
///                  "fontSizes": {"h1": "40px", "h2": "32px", "h3": "24px", "body": "16px"}},
///   "spacing": {"baseUnit": 8},
///   "components": {"buttonPrimary": {"background", "textColor", "borderRadius", "fontFamily"},
///                  "buttonSecondary": {...} | null},
///   "images": {"logo": "https://.." | null, "favicon": "https://.." | null}
/// }
/// ```
///
/// Choices are frequency based: `background` is the most frequent `background-color`,
/// `textPrimary` the most frequent `color`; `primary` is the most common *chromatic* (not
/// near-gray) button background, else the most frequent chromatic color; `secondary` and
/// `accent` are the next distinct chromatic colors. `colorScheme` falls back to the background
/// luminance. Font families are the first family of each stack, most frequent first. `body` is
/// the most frequent font size and `h1`–`h3` the largest distinct sizes above it. `baseUnit` is
/// the largest of 8, 6, 5, 4, 2 px that divides at least 60% of the weighted spacing values,
/// else the most frequent value. Unknown values are omitted (shown as `null` above): the pinned
/// schema has no nullable branding fields.
#[must_use]
pub fn branding_from_styles(dump: &Value) -> Value {
    let colors = parse_colors(dump);
    let buttons = parse_buttons(dump);

    let most_frequent = |property: &str| -> Option<String> {
        ranked(
            colors
                .iter()
                .filter(|c| c.property == property)
                .map(|c| (c.hex.clone(), c.count)),
        )
        .into_iter()
        .next()
    };
    let background = most_frequent("background-color");
    let text_primary = most_frequent("color");

    let mut chromatic = ranked(
        colors
            .iter()
            .filter(|c| c.chromatic)
            .map(|c| (c.hex.clone(), c.count)),
    );
    let button_primary = ranked(
        buttons
            .iter()
            .filter_map(|b| b.background.as_ref())
            .filter_map(|bg| parse_color(bg))
            .filter(|c| c.chromatic)
            .map(|c| (c.hex, 1)),
    )
    .into_iter()
    .next();
    if let Some(primary) = &button_primary {
        chromatic.retain(|c| c != primary);
        chromatic.insert(0, primary.clone());
    }
    let mut chromatic = chromatic.into_iter();
    let primary = chromatic.next();
    let secondary = chromatic.next();
    let accent = chromatic.next();

    let color_scheme = dump
        .get("colorScheme")
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "light" | "dark"))
        .map(str::to_owned)
        .or_else(|| {
            background
                .as_deref()
                .and_then(parse_color)
                .map(|c| if c.luminance < 0.5 { "dark" } else { "light" }.to_owned())
        });

    let fonts = parse_fonts(dump);
    let font_sizes = font_sizes(dump);
    let base_unit = base_unit(dump);

    let mut button_styles = ranked(buttons.iter().map(|b| (b.clone(), 1))).into_iter();
    let button_json = |b: Button| {
        json!({
            "background": b.background.as_deref().map(normalize_color),
            "textColor": b.color.as_deref().map(normalize_color),
            "borderRadius": b.border_radius,
            "fontFamily": b.font_family.as_deref().map(first_family),
        })
    };

    let logo = dump
        .get("logo")
        .and_then(|l| l.get("src"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let favicon = dump
        .get("favicon")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut branding = json!({
        "colorScheme": color_scheme,
        "colors": {
            "primary": primary,
            "secondary": secondary,
            "accent": accent,
            "background": background,
            "textPrimary": text_primary,
        },
        "fonts": fonts.iter().map(|f| json!({"family": f})).collect::<Vec<_>>(),
        "typography": {
            "fontFamilies": {"primary": fonts.first()},
            "fontSizes": font_sizes,
        },
        "spacing": {"baseUnit": base_unit},
        "components": {
            "buttonPrimary": button_styles.next().map(button_json),
            "buttonSecondary": button_styles.next().map(button_json),
        },
        "images": {"logo": logo, "favicon": favicon},
    });
    prune_nulls(&mut branding);
    branding
}

/// Items ordered by total weight (descending), ties by first appearance.
fn ranked<T: PartialEq>(items: impl IntoIterator<Item = (T, u64)>) -> Vec<T> {
    let mut totals: Vec<(T, u64)> = Vec::new();
    for (item, weight) in items {
        match totals.iter_mut().find(|(t, _)| *t == item) {
            Some((_, total)) => *total = total.saturating_add(weight),
            None => totals.push((item, weight)),
        }
    }
    // Stable sort keeps first-appearance order for ties.
    totals.sort_by_key(|t| std::cmp::Reverse(t.1));
    totals.into_iter().map(|(t, _)| t).collect()
}

fn entries<'a>(dump: &'a Value, key: &str) -> impl Iterator<Item = &'a Map<String, Value>> {
    dump.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
}

fn count(entry: &Map<String, Value>) -> u64 {
    entry.get("count").and_then(Value::as_u64).unwrap_or(1)
}

#[derive(Debug, Clone, PartialEq)]
struct Color {
    hex: String,
    property: String,
    count: u64,
    chromatic: bool,
    luminance: f64,
}

fn parse_colors(dump: &Value) -> Vec<Color> {
    entries(dump, "colors")
        .filter_map(|e| {
            let mut color = parse_color(e.get("value")?.as_str()?)?;
            color.property = e
                .get("property")
                .and_then(Value::as_str)
                .unwrap_or("color")
                .to_owned();
            color.count = count(e);
            Some(color)
        })
        .collect()
}

/// Parse `#rgb`, `#rrggbb`, `#rrggbbaa`, `rgb()`, `rgba()`, `white`, `black`. Transparent
/// colors yield `None`.
fn parse_color(raw: &str) -> Option<Color> {
    let s = raw.trim().to_ascii_lowercase();
    let (r, g, b, a) = if let Some(hex) = s.strip_prefix('#') {
        let digits: Vec<u8> = hex
            .chars()
            .map(|c| c.to_digit(16).and_then(|d| u8::try_from(d).ok()))
            .collect::<Option<_>>()?;
        match digits.as_slice() {
            [r, g, b] => (r * 17, g * 17, b * 17, 1.0),
            [r1, r2, g1, g2, b1, b2] => (r1 * 16 + r2, g1 * 16 + g2, b1 * 16 + b2, 1.0),
            [r1, r2, g1, g2, b1, b2, a1, a2] => (
                r1 * 16 + r2,
                g1 * 16 + g2,
                b1 * 16 + b2,
                f64::from(a1 * 16 + a2) / 255.0,
            ),
            _ => return None,
        }
    } else if let Some(args) = s
        .strip_prefix("rgba(")
        .or_else(|| s.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let parts: Vec<&str> = args
            .split(|c: char| c == ',' || c == '/' || c.is_ascii_whitespace())
            .filter(|p| !p.is_empty())
            .collect();
        let channel = |p: &str| -> Option<u8> {
            let v: f64 = p.parse().ok()?;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to 0..=255 first"
            )]
            Some(v.clamp(0.0, 255.0).round() as u8)
        };
        let alpha = match parts.get(3) {
            Some(p) => match p.strip_suffix('%') {
                Some(pct) => pct.parse::<f64>().ok()? / 100.0,
                None => p.parse::<f64>().ok()?,
            },
            None => 1.0,
        };
        (
            channel(parts.first()?)?,
            channel(parts.get(1)?)?,
            channel(parts.get(2)?)?,
            alpha,
        )
    } else {
        match s.as_str() {
            "white" => (255, 255, 255, 1.0),
            "black" => (0, 0, 0, 1.0),
            _ => return None,
        }
    };
    if a <= 0.0 {
        return None;
    }
    let (rf, gf, bf) = (
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
    );
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let lightness = f64::midpoint(max, min);
    let saturation = if max == min {
        0.0
    } else {
        (max - min) / (1.0 - (2.0 * lightness - 1.0).abs())
    };
    Some(Color {
        hex: format!("#{r:02x}{g:02x}{b:02x}"),
        property: String::new(),
        count: 1,
        chromatic: saturation > 0.25 && lightness > 0.1 && lightness < 0.92,
        luminance: 0.2126 * rf + 0.7152 * gf + 0.0722 * bf,
    })
}

/// A color as `#rrggbb` when parseable, else as given.
fn normalize_color(raw: &str) -> String {
    parse_color(raw).map_or_else(|| raw.trim().to_owned(), |c| c.hex)
}

/// The first family of a font stack, unquoted.
fn first_family(stack: &str) -> String {
    stack
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_owned()
}

const GENERIC_FAMILIES: &[&str] = &[
    "serif",
    "sans-serif",
    "monospace",
    "cursive",
    "fantasy",
    "system-ui",
    "ui-sans-serif",
    "ui-serif",
    "ui-monospace",
    "-apple-system",
];

fn parse_fonts(dump: &Value) -> Vec<String> {
    let families = ranked(
        entries(dump, "fonts")
            .filter_map(|e| Some((first_family(e.get("family")?.as_str()?), count(e))))
            .filter(|(f, _)| !f.is_empty()),
    );
    let (specific, generic): (Vec<String>, Vec<String>) = families
        .into_iter()
        .partition(|f| !GENERIC_FAMILIES.contains(&f.to_ascii_lowercase().as_str()));
    if specific.is_empty() {
        generic
    } else {
        specific
    }
}

fn px_entries(dump: &Value, key: &str) -> Vec<(f64, u64)> {
    entries(dump, key)
        .filter_map(|e| {
            let px = e.get("px")?.as_f64()?;
            (px.is_finite() && px > 0.0).then_some((px, count(e)))
        })
        .collect()
}

fn px(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{v:.0}px")
    } else {
        format!("{v}px")
    }
}

fn font_sizes(dump: &Value) -> Value {
    let sizes = px_entries(dump, "fontSizes");
    let mut totals: BTreeMap<u64, u64> = BTreeMap::new();
    for (size, weight) in &sizes {
        let total = totals.entry(size.to_bits()).or_insert(0);
        *total = total.saturating_add(*weight);
    }
    let body = totals
        .iter()
        .max_by(|a, b| {
            a.1.cmp(b.1)
                .then(f64::from_bits(*b.0).total_cmp(&f64::from_bits(*a.0)))
        })
        .map(|(bits, _)| f64::from_bits(*bits));
    let mut out = Map::new();
    if let Some(body) = body {
        let mut larger: Vec<f64> = totals
            .keys()
            .map(|b| f64::from_bits(*b))
            .filter(|s| *s > body)
            .collect();
        larger.sort_by(|a, b| b.total_cmp(a));
        for (name, size) in ["h1", "h2", "h3"].iter().zip(larger) {
            out.insert((*name).to_owned(), Value::String(px(size)));
        }
        out.insert("body".to_owned(), Value::String(px(body)));
    }
    Value::Object(out)
}

/// Drop `null` members recursively: the pinned `branding` schema types every field and has no
/// nullable ones, so an unknown value is an absent key.
fn prune_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(prune_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(prune_nulls),
        _ => {}
    }
}

fn base_unit(dump: &Value) -> Value {
    let spacing = px_entries(dump, "spacing");
    let total = spacing
        .iter()
        .fold(0u64, |acc, (_, w)| acc.saturating_add(*w));
    if total == 0 {
        return Value::Null;
    }
    for unit in [8.0, 6.0, 5.0, 4.0, 2.0] {
        let divisible = spacing
            .iter()
            .filter(|(v, _)| (v / unit).fract() == 0.0)
            .fold(0u64, |acc, (_, w)| acc.saturating_add(*w));
        #[expect(clippy::cast_precision_loss, reason = "weights feed a ratio")]
        if divisible as f64 >= 0.6 * total as f64 {
            return json!(unit as u64);
        }
    }
    let most = ranked(spacing.iter().map(|(v, w)| (v.to_bits(), *w)))
        .into_iter()
        .next()
        .map(f64::from_bits);
    most.map_or(Value::Null, |v| json!(v))
}

#[derive(Debug, Clone, PartialEq)]
struct Button {
    background: Option<String>,
    color: Option<String>,
    border_radius: Option<String>,
    font_family: Option<String>,
}

fn parse_buttons(dump: &Value) -> Vec<Button> {
    let field =
        |e: &Map<String, Value>, k: &str| e.get(k).and_then(Value::as_str).map(str::to_owned);
    entries(dump, "buttons")
        .map(|e| Button {
            background: field(e, "background"),
            color: field(e, "color"),
            border_radius: field(e, "borderRadius"),
            font_family: field(e, "fontFamily"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_dump() {
        let dump = json!({
            "colors": [
                {"value": "rgb(255, 255, 255)", "property": "background-color", "count": 50},
                {"value": "#1a1a1a", "property": "color", "count": 80},
                {"value": "#0055ff", "property": "background-color", "count": 6},
                {"value": "rgba(0, 0, 0, 0)", "property": "background-color", "count": 500},
                {"value": "#ff6600", "property": "color", "count": 9},
                {"value": "#22aa44", "property": "border-color", "count": 3},
                {"value": "#cccccc", "property": "border-color", "count": 30}
            ],
            "fonts": [
                {"family": "\"Inter\", sans-serif", "count": 90},
                {"family": "Georgia, serif", "count": 10},
                {"family": "sans-serif", "count": 200}
            ],
            "fontSizes": [{"px": 16, "count": 60}, {"px": 40, "count": 2}, {"px": 24, "count": 5}, {"px": 14, "count": 20}],
            "spacing": [{"px": 8, "count": 20}, {"px": 16, "count": 30}, {"px": 4, "count": 5}, {"px": 24, "count": 10}],
            "buttons": [
                {"background": "#0055ff", "color": "#ffffff", "borderRadius": "4px", "fontFamily": "Inter, sans-serif"},
                {"background": "#0055FF", "color": "#fff", "borderRadius": "4px", "fontFamily": "Inter, sans-serif"},
                {"background": "transparent", "color": "#0055ff", "borderRadius": "4px"}
            ],
            "logo": {"src": "https://brand.test/logo.svg", "alt": "Brand"},
            "favicon": "https://brand.test/favicon.ico",
            "colorScheme": null
        });
        let out = branding_from_styles(&dump);
        assert_eq!(out["colorScheme"], "light");
        assert_eq!(out["colors"]["background"], "#ffffff");
        assert_eq!(out["colors"]["textPrimary"], "#1a1a1a");
        assert_eq!(out["colors"]["primary"], "#0055ff");
        assert_eq!(out["colors"]["secondary"], "#ff6600");
        assert_eq!(out["colors"]["accent"], "#22aa44");
        assert_eq!(
            out["fonts"],
            json!([{"family": "Inter"}, {"family": "Georgia"}])
        );
        assert_eq!(out["typography"]["fontFamilies"]["primary"], "Inter");
        assert_eq!(
            out["typography"]["fontSizes"],
            json!({"h1": "40px", "h2": "24px", "body": "16px"})
        );
        assert_eq!(out["spacing"]["baseUnit"], 8);
        assert_eq!(out["components"]["buttonPrimary"]["background"], "#0055ff");
        assert_eq!(out["components"]["buttonPrimary"]["textColor"], "#ffffff");
        assert_eq!(out["components"]["buttonPrimary"]["fontFamily"], "Inter");
        assert_eq!(out["images"]["logo"], "https://brand.test/logo.svg");
        assert_eq!(out["images"]["favicon"], "https://brand.test/favicon.ico");
    }

    #[test]
    fn empty_and_garbage_dumps() {
        let out = branding_from_styles(&json!({}));
        assert_eq!(out["colorScheme"], Value::Null);
        assert_eq!(out["colors"]["primary"], Value::Null);
        assert_eq!(out["fonts"], json!([]));
        assert_eq!(out["typography"]["fontSizes"], json!({}));
        assert_eq!(out["spacing"]["baseUnit"], Value::Null);
        assert_eq!(out["components"]["buttonPrimary"], Value::Null);
        assert_eq!(out["images"]["logo"], Value::Null);

        for garbage in [
            json!(null),
            json!([1, 2]),
            json!({"colors": "red", "fonts": [1, null, {"family": 3}], "fontSizes": [{"px": "big"}, {"px": -4}],
                   "spacing": [{"px": 1e308, "count": 18446744073709551615u64}, {"px": 3, "count": 1}], "buttons": [null, {}],
                   "logo": "x", "colorScheme": "purple"}),
            json!({"colors": [{"value": "#12"}, {"value": "rgb(1,2)"}, {"value": "rgba(a,b,c,d)"}, {"value": "#gggggg"}]}),
        ] {
            let out = branding_from_styles(&garbage);
            assert!(out.is_object());
        }
    }

    #[test]
    fn dark_scheme_from_background() {
        let dump =
            json!({"colors": [{"value": "#101010", "property": "background-color", "count": 3}]});
        assert_eq!(branding_from_styles(&dump)["colorScheme"], "dark");
    }
}
