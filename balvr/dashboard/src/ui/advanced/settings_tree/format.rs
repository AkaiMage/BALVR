//! Number display, parsing and stepping. Settings floats are mostly f32, so values read back
//! with noise (0.9 as 0.8999999761581421): they display rounded to 6 significant digits.

use serde_json as json;
use settings_schema::{NumberType, NumericGuiType};

const SIGNIFICANT_DIGITS: i32 = 6;

fn format_float(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value == 0.0 {
        return "0".into();
    }

    let magnitude = value.abs().log10().floor() as i32;
    let decimals = (SIGNIFICANT_DIGITS - 1 - magnitude).clamp(0, 15) as usize;
    let text = format!("{value:.decimals$}");
    let text = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        &text
    };

    if text == "-0" {
        "0".into()
    } else {
        text.into()
    }
}

pub fn format_number(value: f64, ty: NumberType) -> String {
    match ty {
        NumberType::Float => format_float(value),
        NumberType::UnsignedInteger | NumberType::SignedInteger => {
            format!("{}", value.round() as i64)
        }
    }
}

/// Text of a session number value, empty when the value is not a number
pub fn format_json_number(value: &json::Value, ty: NumberType) -> String {
    value
        .as_f64()
        .map(|value| format_number(value, ty))
        .unwrap_or_default()
}

pub fn round_significant(value: f64) -> f64 {
    format_float(value).parse().unwrap_or(value)
}

/// The JSON a number setting is stored as. None for non-finite values.
pub fn to_json(value: f64, ty: NumberType) -> Option<json::Value> {
    if !value.is_finite() {
        return None;
    }

    Some(match ty {
        NumberType::UnsignedInteger => json::Value::from(value.abs().round() as u64),
        NumberType::SignedInteger => json::Value::from(value.round() as i64),
        NumberType::Float => json::Value::Number(json::Number::from_f64(value)?),
    })
}

pub fn parse(text: &str, ty: NumberType) -> Option<json::Value> {
    to_json(text.trim().parse::<f64>().ok()?, ty)
}

pub fn numbers_eq(a: f64, b: f64) -> bool {
    (a - b).abs() <= f32::EPSILON as f64 * a.abs().max(b.abs()).max(1.0)
}

fn decimals_of(step: f64) -> usize {
    let text = format_float(step);
    text.split_once('.')
        .map_or(0, |(_, fraction)| fraction.len())
}

/// Snaps a slider value to the slider step, removing the f32 noise the slider introduces.
pub fn snap_to_step(value: f64, step: f64, ty: NumberType) -> f64 {
    match ty {
        NumberType::Float => {
            let snapped = (value / step).round() * step;
            let factor = 10f64.powi(decimals_of(step) as i32);
            round_significant((snapped * factor).round() / factor)
        }
        NumberType::UnsignedInteger | NumberType::SignedInteger => value.round(),
    }
}

/// Step of the slider and of the +/- buttons
pub fn step(gui: &NumericGuiType, ty: NumberType, value: f64) -> f64 {
    let integer = !matches!(ty, NumberType::Float);
    match gui {
        NumericGuiType::Slider {
            step: Some(step), ..
        } => *step,
        NumericGuiType::Slider {
            range, logarithmic, ..
        } => {
            if integer {
                1.0
            } else if *logarithmic && *range.start() > 0.0 {
                10f64.powi(range.start().log10().floor() as i32 - 1)
            } else {
                let span = (range.end() - range.start()).abs();
                if span > 0.0 {
                    10f64.powi(span.log10().floor() as i32 - 2)
                } else {
                    0.01
                }
            }
        }
        NumericGuiType::TextBox => {
            if integer {
                1.0
            } else if value != 0.0 && value.is_finite() {
                // One digit below the leading one: 1.5 steps by 0.1, 90 by 1, 0.002 by 0.0001
                10f64.powi(value.abs().log10().floor() as i32 - 1)
            } else {
                0.1
            }
        }
    }
}
