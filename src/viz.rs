//! Charts from iotadb's own query results: hand-written SVG, no plotting dependency.
//!
//! The data source is the read surface itself: [`series_from_ndjson`] reads exactly the rows
//! `GET /<table>` streams (`{"key":...,"value":...}` per line) and [`bar_chart_svg`] turns them
//! into one SVG document. The HTTP face mounts the pair as `GET /<table>/chart.svg`, so a chart
//! is never a second read of the store - it is a rendering of the same rows a client would get.
//!
//! The output is deterministic (no timestamps, fixed geometry, three-decimal numbers), so a test
//! can parse the SVG back and assert the plotted series' extents without a GUI or a browser.
//!
//! Rendering rules, stated rather than implied:
//!
//! - a non-finite value (NaN, infinity) is skipped: it has no position on an axis, and drawing it
//!   at zero would be a lie about the data;
//! - the baseline is value 0, so negative values extend below it and the axis covers both signs;
//! - labels are XML-escaped and truncated in the drawing (the full label rides in `<title>`);
//! - an empty series still produces a valid SVG, with a "no rows" line rather than an empty plot.

use serde_json::Value;

/// The SVG canvas width, in user units.
pub const WIDTH: f64 = 800.0;
/// The SVG canvas height, in user units.
pub const HEIGHT: f64 = 400.0;
/// The plot's left margin, leaving room for the value axis.
const MARGIN_LEFT: f64 = 70.0;
/// The plot's right margin.
const MARGIN_RIGHT: f64 = 20.0;
/// The plot's top margin, leaving room for the title.
const MARGIN_TOP: f64 = 50.0;
/// The plot's bottom margin, leaving room for the category labels.
const MARGIN_BOTTOM: f64 = 70.0;

/// The plot's left edge.
const PLOT_X: f64 = MARGIN_LEFT;
/// The plot's top edge.
const PLOT_Y: f64 = MARGIN_TOP;
/// The plot's width.
const PLOT_W: f64 = WIDTH - MARGIN_LEFT - MARGIN_RIGHT;
/// The plot's height.
const PLOT_H: f64 = HEIGHT - MARGIN_TOP - MARGIN_BOTTOM;

/// A number formatted for the SVG: at most three decimals, trailing zeros trimmed.
fn num(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-0" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// Escape text for XML character data or a double-quoted attribute.
#[must_use]
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// The label as drawn: at most 14 characters, an ellipsis standing for the rest.
fn short_label(label: &str) -> String {
    let mut chars = label.chars();
    let head: String = chars.by_ref().take(14).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Read `(label, value)` pairs from the NDJSON body of iotadb's read surface.
///
/// `x` names the field to use as the label (a string field, or any scalar rendered as its JSON
/// text) and `y` the field to plot (a JSON number, or a string that parses as one). Every line
/// must be a JSON object carrying both fields; an empty line is skipped.
///
/// # Errors
/// Returns a message naming the offending line when a line is not JSON, is not an object, lacks
/// a field, or carries a `y` that is not a number.
pub fn series_from_ndjson(ndjson: &str, x: &str, y: &str) -> Result<Vec<(String, f64)>, String> {
    let mut out = Vec::new();
    for (i, line) in ndjson.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let n = i + 1;
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("line {n}: not JSON: {e}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| format!("line {n}: not a JSON object"))?;
        let xv = object
            .get(x)
            .ok_or_else(|| format!("line {n}: no field `{x}`"))?;
        let label = match xv {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let yv = object
            .get(y)
            .ok_or_else(|| format!("line {n}: no field `{y}`"))?;
        let value = match yv {
            Value::Number(n) => n
                .as_f64()
                .ok_or_else(|| format!("line {n}: `{y}` is not a finite number"))?,
            Value::String(s) => s
                .parse::<f64>()
                .map_err(|_| format!("line {n}: `{y}` is not a number: {s:?}"))?,
            other => return Err(format!("line {n}: `{y}` is not a number: {other}")),
        };
        out.push((label, value));
    }
    Ok(out)
}

/// Render a bar chart of `series` as one SVG document.
///
/// Bars grow up from the value-0 baseline for positive values and down for negative ones; the
/// value axis spans the series' full extent (and always includes 0). Each bar carries its label
/// and value as `data-` attributes and in a `<title>`, so the drawing is also readable back.
#[must_use]
pub fn bar_chart_svg(title: &str, series: &[(String, f64)]) -> String {
    let plotted: Vec<&(String, f64)> = series.iter().filter(|(_, v)| v.is_finite()).collect();
    let mut svg = String::new();
    svg.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\" role=\"img\">\n",
        num(WIDTH),
        num(HEIGHT),
        num(WIDTH),
        num(HEIGHT)
    ));
    svg.push_str(&format!("<title>{}</title>\n", xml_escape(title)));
    svg.push_str("<style>text{font-family:sans-serif;font-size:11px}.bar{fill:#3b6ea5}.bar:hover{fill:#2c527a}.axis{stroke:#333;stroke-width:1}.grid{stroke:#ddd;stroke-width:1}.tick{fill:#555}</style>\n");

    // The plot frame.
    svg.push_str(&format!(
        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"#fafafa\" stroke=\"#ccc\"/>\n",
        num(PLOT_X),
        num(PLOT_Y),
        num(PLOT_W),
        num(PLOT_H)
    ));
    svg.push_str(&format!(
        "<text x=\"{}\" y=\"24\" font-size=\"15\" font-weight=\"bold\">{}</text>\n",
        num(MARGIN_LEFT),
        xml_escape(title)
    ));

    if plotted.is_empty() {
        svg.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" class=\"tick\">no rows</text>\n",
            num(PLOT_X + PLOT_W / 2.0 - 24.0),
            num(PLOT_Y + PLOT_H / 2.0)
        ));
        svg.push_str("</svg>\n");
        return svg;
    }

    let mut min = 0.0_f64;
    let mut max = 0.0_f64;
    for (_, v) in &plotted {
        min = min.min(*v);
        max = max.max(*v);
    }
    let span = max - min;
    let baseline = if span == 0.0 {
        PLOT_Y + PLOT_H
    } else {
        PLOT_Y + PLOT_H * (max / span)
    };

    // The value grid: five evenly spaced ticks across [min, max].
    let ticks = 5;
    for i in 0..=ticks {
        let t = i as f64 / ticks as f64;
        let value = min + span * t;
        let y = PLOT_Y + PLOT_H * (1.0 - t);
        svg.push_str(&format!(
            "<line class=\"grid\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/>\n",
            num(PLOT_X),
            num(y),
            num(PLOT_X + PLOT_W),
            num(y)
        ));
        svg.push_str(&format!(
            "<text class=\"tick\" x=\"{}\" y=\"{}\" text-anchor=\"end\">{}</text>\n",
            num(PLOT_X - 6.0),
            num(y + 4.0),
            num(value)
        ));
    }

    // The bars.
    let band = PLOT_W / plotted.len() as f64;
    let bar_w = band * 0.7;
    for (i, (label, value)) in plotted.iter().enumerate() {
        let x = PLOT_X + band * i as f64 + band * 0.15;
        let height = if span == 0.0 {
            0.0
        } else {
            value.abs() / span * PLOT_H
        };
        let y = if *value >= 0.0 {
            baseline - height
        } else {
            baseline
        };
        let short = xml_escape(&short_label(label));
        let label = xml_escape(label);
        svg.push_str(&format!(
            "<rect class=\"bar\" x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" data-label=\"{}\" data-value=\"{}\"><title>{}: {}</title></rect>\n",
            num(x),
            num(y),
            num(bar_w),
            num(height),
            label,
            num(*value),
            label,
            num(*value)
        ));
        let cx = x + bar_w / 2.0;
        let ty = PLOT_Y + PLOT_H + 16.0;
        svg.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" text-anchor=\"end\" transform=\"rotate(-35 {} {})\">{}</text>\n",
            num(cx),
            num(ty),
            num(cx),
            num(ty),
            short
        ));
    }

    // The zero line, drawn over the bars' feet so the baseline is visible.
    svg.push_str(&format!(
        "<line class=\"axis\" x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"/>\n",
        num(PLOT_X),
        num(baseline),
        num(PLOT_X + PLOT_W),
        num(baseline)
    ));
    svg.push_str("</svg>\n");
    svg
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Parse the `<rect .../>` elements back out of an SVG document: attribute name -> value.
    fn rects(svg: &str) -> Vec<BTreeMap<String, String>> {
        let mut out = Vec::new();
        let mut rest = svg;
        while let Some(start) = rest.find("<rect ") {
            rest = &rest[start + "<rect ".len()..];
            let end = rest.find('>').expect("a rect element ends");
            let body = &rest[..end];
            let mut attrs = BTreeMap::new();
            for pair in body.split_whitespace() {
                if let Some((k, v)) = pair.split_once('=') {
                    attrs.insert(k.to_string(), v.trim_matches('"').to_string());
                }
            }
            out.push(attrs);
            rest = &rest[end..];
        }
        out
    }

    #[test]
    fn a_bar_chart_plots_each_series_extent() {
        let series = vec![
            ("a".to_string(), 3.0),
            ("b".to_string(), 10.0),
            ("c".to_string(), 1.0),
        ];
        let svg = bar_chart_svg("extents", &series);
        assert!(svg.starts_with("<svg "), "the output is an SVG document");
        assert!(svg.trim_end().ends_with("</svg>"), "and it is closed");
        let bars = rects(&svg);
        // The frame rect comes first; then one rect per bar.
        assert_eq!(bars.len(), 4, "one frame plus one bar per point");
        let bars = &bars[1..];
        for (i, (label, value)) in series.iter().enumerate() {
            assert_eq!(bars[i]["data-label"], *label);
            assert_eq!(bars[i]["data-value"], num(*value));
        }
        // The extents: the largest value is the tallest bar and touches the plot's top; the
        // smallest is the shortest; and the heights are proportional to the values.
        let h: Vec<f64> = bars
            .iter()
            .map(|b| b["height"].parse::<f64>().unwrap())
            .collect();
        assert!(h[1] > h[0] && h[0] > h[2], "heights follow values: {h:?}");
        assert!(
            (h[1] - PLOT_H).abs() < 0.01,
            "the maximum fills the plot: {}",
            h[1]
        );
        assert!(
            (h[0] / h[1] - 0.3).abs() < 0.01,
            "3 of 10 is 30% of the height"
        );
        assert!(
            (h[2] / h[1] - 0.1).abs() < 0.01,
            "1 of 10 is 10% of the height"
        );
        // And the bars are ordered left to right without overlapping.
        let x: Vec<f64> = bars
            .iter()
            .map(|b| b["x"].parse::<f64>().unwrap())
            .collect();
        let w: f64 = bars[0]["width"].parse().unwrap();
        assert!(x[0] < x[1] && x[1] < x[2]);
        assert!(x[1] >= x[0] + w && x[2] >= x[1] + w, "bars do not overlap");
    }

    #[test]
    fn an_empty_series_is_still_a_valid_svg() {
        let svg = bar_chart_svg("nothing", &[]);
        assert!(svg.contains("no rows"), "the empty plot says so");
        assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"));
        assert_eq!(rects(&svg).len(), 1, "only the frame is drawn");
    }

    #[test]
    fn negative_values_extend_below_the_baseline() {
        let svg = bar_chart_svg("signed", &[("up".into(), 4.0), ("down".into(), -2.0)]);
        let bars = rects(&svg);
        let up: f64 = bars[1]["y"].parse().unwrap();
        let down: f64 = bars[2]["y"].parse().unwrap();
        let up_h: f64 = bars[1]["height"].parse().unwrap();
        let down_h: f64 = bars[2]["height"].parse().unwrap();
        assert!(
            (up + up_h - down).abs() < 0.01,
            "the negative bar starts at the baseline the positive one ends at"
        );
        assert!(
            (down_h / up_h - 0.5).abs() < 0.01,
            "2 of 4 is half the height"
        );
    }

    #[test]
    fn a_non_finite_value_is_not_drawn_and_labels_are_escaped() {
        let svg = bar_chart_svg("odd <&>", &[("a<b".into(), 2.0), ("nan".into(), f64::NAN)]);
        let bars = rects(&svg);
        assert_eq!(bars.len(), 2, "the frame plus the one finite bar");
        assert_eq!(bars[1]["data-label"], "a&lt;b");
        assert!(svg.contains("<title>odd &lt;&amp;&gt;</title>"));
    }

    #[test]
    fn the_series_is_read_from_the_read_surface_rows() {
        let body = "{\"key\":\"/\",\"value\":45}\n{\"key\":\"/pricing\",\"value\":7}\n";
        let series = series_from_ndjson(body, "key", "value").unwrap();
        assert_eq!(
            series,
            vec![("/".to_string(), 45.0), ("/pricing".to_string(), 7.0)]
        );

        // A numeric label field and a numeric string are both accepted.
        let series = series_from_ndjson("{\"step\":1,\"loss\":\"0.5\"}\n", "step", "loss").unwrap();
        assert_eq!(series, vec![("1".to_string(), 0.5)]);

        // Each refusal names what is wrong.
        assert!(series_from_ndjson("not json\n", "key", "value")
            .unwrap_err()
            .contains("line 1"));
        assert!(series_from_ndjson("{\"key\":\"a\"}\n", "key", "value")
            .unwrap_err()
            .contains("no field `value`"));
        assert!(
            series_from_ndjson("{\"key\":\"a\",\"value\":\"x\"}\n", "key", "value")
                .unwrap_err()
                .contains("not a number")
        );
    }
}
