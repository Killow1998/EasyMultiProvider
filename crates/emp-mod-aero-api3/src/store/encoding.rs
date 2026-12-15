use serde_json::value::{RawValue, to_raw_value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write};

pub fn session_key(caller_id: &str, session: &str, request_model: &str) -> String {
    let scope = [caller_id, session, request_model];
    let values = if caller_id == "local" {
        &scope[1..]
    } else {
        &scope[..]
    };
    digest(&to_raw_value(values).unwrap()).unwrap()
}

pub fn digest(value: &RawValue) -> serde_json::Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(python_json(value)?.as_bytes())
    ))
}

pub fn python_json(value: &RawValue) -> serde_json::Result<String> {
    let mut output = String::new();
    encode(value, &mut output)?;
    Ok(output)
}

fn encode(value: &RawValue, output: &mut String) -> serde_json::Result<()> {
    let raw = value.get();
    match raw.as_bytes()[0] {
        b'{' => {
            let fields: BTreeMap<String, &RawValue> = serde_json::from_str(raw)?;
            output.push('{');
            for (index, (key, value)) in fields.into_iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                output.push_str(&serde_json::to_string(&key)?);
                output.push_str(": ");
                encode(value, output)?;
            }
            output.push('}');
        }
        b'[' => {
            let items: Vec<&RawValue> = serde_json::from_str(raw)?;
            output.push('[');
            for (index, item) in items.into_iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                encode(item, output)?;
            }
            output.push(']');
        }
        b'"' => output.push_str(&serde_json::to_string(&serde_json::from_str::<String>(
            raw,
        )?)?),
        b'-' | b'0'..=b'9' if raw.contains(['.', 'e', 'E']) => {
            encode_float(raw.parse().unwrap(), output);
        }
        _ => output.push_str(if raw == "-0" { "0" } else { raw }),
    }
    Ok(())
}

fn encode_float(value: f64, output: &mut String) {
    if value.is_infinite() {
        output.push_str(if value.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        });
        return;
    }
    if value.is_sign_negative() {
        output.push('-');
    }
    let mut buffer = ryu::Buffer::new();
    let rendered = buffer.format_finite(value.abs());
    if let Some((mantissa, exponent)) = rendered.split_once('e') {
        write!(
            output,
            "{mantissa}e{:+03}",
            exponent.parse::<i32>().unwrap()
        )
        .unwrap();
    } else if let Some(digits) = rendered.strip_prefix("0.0000") {
        let (first, rest) = digits.split_at(1);
        output.push_str(first);
        if !rest.is_empty() {
            output.push('.');
            output.push_str(rest);
        }
        output.push_str("e-05");
    } else {
        output.push_str(rendered);
    }
}
