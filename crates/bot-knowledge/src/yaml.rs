//! Strict YAML 1.2 parser (rejecting duplicate keys, anchors, aliases, and multi-doc) and frontmatter splitter.

use crate::model::KnowledgeError;
use saphyr_parser::{Event, Parser, ScalarStyle};
use serde_json::{Map, Number, Value};

const MAX_NODES: usize = 20_000;
const MAX_SCALAR_BYTES: usize = 256 * 1024;

pub struct SplitFrontmatter<'a> {
    pub yaml: Option<&'a str>,
    pub body: &'a str,
}

/// Splits optional leading `---` YAML frontmatter from Markdown body (handles LF and CRLF).
pub fn split_frontmatter<'a>(
    path: &str,
    text: &'a str,
) -> Result<SplitFrontmatter<'a>, KnowledgeError> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = if let Some(r) = trimmed.strip_prefix("---\n") {
        r
    } else if let Some(r) = trimmed.strip_prefix("---\r\n") {
        r
    } else {
        return Ok(SplitFrontmatter {
            yaml: None,
            body: trimmed,
        });
    };
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped == "---" {
            let yaml = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return Ok(SplitFrontmatter {
                yaml: Some(yaml),
                body,
            });
        }
        offset += line.len();
    }
    if rest[offset..].trim_end_matches('\r') == "---" {
        return Ok(SplitFrontmatter {
            yaml: Some(&rest[..offset]),
            body: "",
        });
    }
    Err(KnowledgeError::Yaml {
        path: path.to_owned(),
        message: "unclosed YAML frontmatter fence (`---`)".to_owned(),
    })
}

enum Frame {
    Seq(Vec<Value>),
    Map {
        map: Map<String, Value>,
        pending: Option<String>,
    },
}

struct Builder<'a> {
    path: &'a str,
    stack: Vec<Frame>,
    root: Option<Value>,
    docs: usize,
    nodes: usize,
}

/// Parses strict YAML 1.2 into a `serde_json::Value`, rejecting duplicate keys, anchors, and aliases.
pub fn parse_strict(path: &str, text: &str) -> Result<Value, KnowledgeError> {
    let mut builder = Builder {
        path,
        stack: Vec::new(),
        root: None,
        docs: 0,
        nodes: 0,
    };
    for item in Parser::new_from_str(text) {
        match item {
            Ok((event, _span)) => builder.event(event)?,
            Err(e) => {
                let marker = e.marker();
                return Err(KnowledgeError::Yaml {
                    path: path.to_owned(),
                    message: format!(
                        "line {}, column {}: {}",
                        marker.line(),
                        marker.col() + 1,
                        e.info()
                    ),
                });
            }
        }
    }
    builder.root.ok_or_else(|| KnowledgeError::Yaml {
        path: path.to_owned(),
        message: "YAML content is empty".to_owned(),
    })
}

impl Builder<'_> {
    fn fail(&self, message: impl Into<String>) -> KnowledgeError {
        KnowledgeError::Yaml {
            path: self.path.to_owned(),
            message: message.into(),
        }
    }

    fn bump(&mut self) -> Result<(), KnowledgeError> {
        self.nodes += 1;
        if self.nodes > MAX_NODES {
            return Err(self.fail("YAML exceeds maximum node count"));
        }
        Ok(())
    }

    fn push_value(&mut self, value: Value) -> Result<(), KnowledgeError> {
        match self.stack.last_mut() {
            None => {
                self.root = Some(value);
                Ok(())
            }
            Some(Frame::Seq(items)) => {
                items.push(value);
                Ok(())
            }
            Some(Frame::Map { map, pending }) => {
                if let Some(key) = pending.take() {
                    if map.contains_key(&key) {
                        return Err(self.fail(format!("duplicate YAML key `{key}`")));
                    }
                    map.insert(key, value);
                    Ok(())
                } else {
                    let Value::String(key) = value else {
                        return Err(self.fail("YAML mapping keys must be strings"));
                    };
                    *pending = Some(key);
                    Ok(())
                }
            }
        }
    }

    fn event(&mut self, event: Event<'_>) -> Result<(), KnowledgeError> {
        match event {
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => Ok(()),
            Event::DocumentStart(_) => {
                self.docs += 1;
                if self.docs > 1 {
                    return Err(self.fail("multi-document YAML is not allowed"));
                }
                Ok(())
            }
            Event::Alias(_) => Err(self.fail("YAML aliases are not allowed")),
            Event::Scalar(raw, style, anchor, tag) => {
                if anchor != 0 || tag.is_some() {
                    return Err(self.fail("YAML anchors and tags are not allowed"));
                }
                self.bump()?;
                if raw.len() > MAX_SCALAR_BYTES {
                    return Err(self.fail("YAML scalar exceeds size limit"));
                }
                let is_map_key =
                    matches!(self.stack.last(), Some(Frame::Map { pending: None, .. }));
                let val = if is_map_key || style != ScalarStyle::Plain {
                    Value::String(raw.into_owned())
                } else {
                    parse_plain_scalar(&raw)
                };
                self.push_value(val)
            }
            Event::SequenceStart(anchor, tag) => {
                if anchor != 0 || tag.is_some() {
                    return Err(self.fail("YAML anchors and tags are not allowed"));
                }
                self.bump()?;
                self.stack.push(Frame::Seq(Vec::new()));
                Ok(())
            }
            Event::SequenceEnd => {
                let Some(Frame::Seq(items)) = self.stack.pop() else {
                    return Err(self.fail("unbalanced YAML sequence"));
                };
                self.push_value(Value::Array(items))
            }
            Event::MappingStart(anchor, tag) => {
                if anchor != 0 || tag.is_some() {
                    return Err(self.fail("YAML anchors and tags are not allowed"));
                }
                self.bump()?;
                self.stack.push(Frame::Map {
                    map: Map::new(),
                    pending: None,
                });
                Ok(())
            }
            Event::MappingEnd => {
                let Some(Frame::Map { map, pending }) = self.stack.pop() else {
                    return Err(self.fail("unbalanced YAML mapping"));
                };
                if pending.is_some() {
                    return Err(self.fail("dangling YAML mapping key"));
                }
                self.push_value(Value::Object(map))
            }
        }
    }
}

fn parse_plain_scalar(raw: &str) -> Value {
    match raw {
        "" | "~" | "null" | "Null" | "NULL" => Value::Null,
        "true" | "True" | "TRUE" => Value::Bool(true),
        "false" | "False" | "FALSE" => Value::Bool(false),
        other => {
            if let Ok(n) = other.parse::<i64>() {
                return Value::Number(Number::from(n));
            }
            if let Ok(n) = other.parse::<u64>() {
                return Value::Number(Number::from(n));
            }
            if let Ok(f) = other.parse::<f64>()
                && f.is_finite()
                && let Some(num) = Number::from_f64(f)
            {
                return Value::Number(num);
            }
            Value::String(other.to_owned())
        }
    }
}
