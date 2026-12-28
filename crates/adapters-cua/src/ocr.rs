//! Bound local OCR evidence before exposing it to QuickJS or raw callers.
use crate::DshCuaError;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Rect {
    fn contains(&self, other: &Self) -> bool {
        other.width > 0
            && other.height > 0
            && self.x <= other.x
            && self.y <= other.y
            && u64::from(other.x) + u64::from(other.width)
                <= u64::from(self.x) + u64::from(self.width)
            && u64::from(other.y) + u64::from(other.height)
                <= u64::from(self.y) + u64::from(self.height)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line<'a> {
    text: &'a str,
    confidence: f64,
    bounds: Rect,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence<'a> {
    width: u32,
    height: u32,
    #[serde(borrow)]
    lines: Vec<Line<'a>>,
    #[serde(rename = "truncated")]
    _truncated: bool,
}

pub(crate) fn validate(params: &Value, output: &Value) -> Result<(), DshCuaError> {
    let invalid = || DshCuaError::new("INVALID_PROVIDER_RESPONSE", "invalid local OCR evidence");
    let Evidence {
        width,
        height,
        lines,
        ..
    } = Evidence::deserialize(output).map_err(|_| invalid())?;
    let full = Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    let crop = params
        .get("region")
        .map(Rect::deserialize)
        .transpose()
        .map_err(|_| invalid())?;
    let region = crop.as_ref().unwrap_or(&full);
    if width > 8192
        || height > 8192
        || !full.contains(region)
        || lines.len() > 100
        || lines.iter().map(|line| line.text.len()).sum::<usize>() > 12_000
        || lines
            .iter()
            .any(|line| !(0.0..=1.0).contains(&line.confidence) || !region.contains(&line.bounds))
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_bounded_non_actionable_lines_in_the_requested_crop_are_accepted() {
        let params = json!({"region":{"x":3,"y":4,"width":20,"height":15}});
        let good = json!({"width":100,"height":50,"truncated":false,"lines":[
            {"text":"LANTERN","confidence":0.9,"bounds":params["region"]}
        ]});
        validate(&params, &good).unwrap();
        for (key, value) in [
            ("confidence", json!(1.1)),
            ("elementId", json!("e")),
            ("text", json!("a".repeat(12_001))),
            ("bounds", json!({"x":2,"y":4,"width":20,"height":15})),
        ] {
            let mut bad = good.clone();
            bad["lines"][0][key] = value;
            assert!(validate(&params, &bad).is_err());
        }
    }
}
