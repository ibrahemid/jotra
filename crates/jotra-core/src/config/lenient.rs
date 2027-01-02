//! The read of `config.toml` the running app makes (ADR-048).
//!
//! [`JotraConfig::parse`] refuses a whole file over one bad value, and a launch
//! has no running copy to keep instead. [`JotraConfig::parse_lenient`] keeps
//! every value that reads, gives each one that does not the value its absence
//! would give, and names it with the line it sits on. A launch runs on the
//! result; a reload takes it only when there is nothing to name.
//!
//! [`ConfigText`] is the step before both: the file's bytes as text.

use std::borrow::Cow;

use serde::Serialize;

use super::{JotraConfig, NotesConfig};
use crate::text_encoding::{decode_detected, TextEncoding};

/// One value in `config.toml` Jotra could not use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigDiagnostic {
    /// Dotted path of the value, such as `editor.font_size`. Empty when none
    /// of the file could be read, which leaves no key to name.
    pub key: String,
    /// One-based line the value, or the syntax error, sits on.
    pub line: u32,
    /// What was wrong with it, in the parser's words.
    pub message: String,
    /// What the file is saved in, when that is why none of it was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<TextEncoding>,
}

/// What a lenient read made of a file.
#[derive(Debug, Clone, PartialEq)]
pub struct LenientConfig {
    /// The settings to run on: the file's own values, with the default in
    /// place of each one a diagnostic names.
    pub config: JotraConfig,
    /// The values left out. Empty when the file read in full.
    pub diagnostics: Vec<ConfigDiagnostic>,
}

/// The text a `config.toml`'s bytes hold.
///
/// TOML is UTF-8, so a file saved as anything else is not TOML, whatever its
/// text says. The notes folder alone is taken out of one.
#[derive(Debug, Clone)]
pub struct ConfigText<'a> {
    text: Cow<'a, str>,
    /// Why the bytes are not UTF-8, when they are not.
    flaw: Option<ConfigDiagnostic>,
}

impl<'a> ConfigText<'a> {
    /// Reads `bytes` in the encoding they are in ([`decode_detected`]).
    pub fn decode(bytes: &'a [u8]) -> Self {
        let read = decode_detected(bytes);
        let flaw = if read.encoding.name() != TextEncoding::utf8().name() {
            Some(ConfigDiagnostic {
                key: String::new(),
                line: 1,
                message: format!("saved as {}, not UTF-8", read.encoding),
                encoding: Some(read.encoding),
            })
        } else if read.replaced {
            let damage = read.text.find(char::REPLACEMENT_CHARACTER);
            Some(ConfigDiagnostic {
                key: String::new(),
                line: line_at(&read.text, damage.unwrap_or_default()),
                message: "holds bytes that are not UTF-8".to_string(),
                encoding: None,
            })
        } else {
            None
        };
        Self {
            text: read.text,
            flaw,
        }
    }

    /// [`JotraConfig::parse`] of the text.
    ///
    /// # Errors
    ///
    /// The parser's own, and a parse error for bytes that are not UTF-8.
    pub fn parse(&self) -> Result<JotraConfig, toml::de::Error> {
        match &self.flaw {
            Some(flaw) => Err(serde::de::Error::custom(&flaw.message)),
            None => JotraConfig::parse(&self.text),
        }
    }

    /// [`JotraConfig::parse_lenient`] of the text. Bytes that are not UTF-8
    /// read as a file that is not TOML: the defaults on the notes folder the
    /// text names, with one diagnostic.
    pub fn parse_lenient(&self) -> LenientConfig {
        let Some(flaw) = &self.flaw else {
            return JotraConfig::parse_lenient(&self.text);
        };
        let mut config = JotraConfig::default();
        config.notes.root = self.notes_root();
        LenientConfig {
            config,
            diagnostics: vec![flaw.clone()],
        }
    }

    /// The notes folder the text names
    /// ([`NotesConfig::root_from_config_text`]), unless some of its bytes were
    /// lost: what is left names another folder.
    pub fn notes_root(&self) -> Option<String> {
        NotesConfig::root_from_config_text(&self.text)
            .filter(|root| self.flaw.is_none() || !root.contains(char::REPLACEMENT_CHARACTER))
    }

    /// The text itself.
    pub fn into_text(self) -> String {
        self.text.into_owned()
    }
}

impl JotraConfig {
    /// Reads `text` keeping every value that can be read.
    ///
    /// A file that reads in full is exactly [`JotraConfig::parse`]. One that is
    /// not TOML runs on [`JotraConfig::default`] with one diagnostic at the
    /// line the parser stopped on, apart from `notes.root`, which is read from
    /// the line that holds it ([`NotesConfig::root_from_config_text`]), so the
    /// launch never moves the notes folder. Otherwise each value that fails is found by
    /// reading it on its own, removed, and named; what is left is read as a
    /// whole, so a removed value falls back to what a file without it reads
    /// as, and the tables around it keep their other values.
    pub fn parse_lenient(text: &str) -> LenientConfig {
        let strict_error = match Self::parse(text) {
            Ok(config) => {
                return LenientConfig {
                    config,
                    diagnostics: Vec::new(),
                }
            }
            Err(error) => error,
        };

        let mut table = match text.parse::<toml::Table>() {
            Ok(table) => table,
            Err(error) => return Self::unreadable(text, &error),
        };

        let mut bad_paths = Vec::new();
        for (key, value) in &table {
            find_unreadable(&[key.as_str()], value, &mut bad_paths);
        }
        let spans = toml::de::DeTable::parse(text).ok();
        let mut diagnostics: Vec<ConfigDiagnostic> = bad_paths
            .iter()
            .map(|(path, message)| ConfigDiagnostic {
                key: path.join("."),
                line: spans
                    .as_ref()
                    .map_or(1, |spans| line_of_path(text, spans.get_ref(), path)),
                message: message.clone(),
                encoding: None,
            })
            .collect();
        for (path, _) in &bad_paths {
            remove_path(&mut table, path);
        }

        match toml::Value::Table(table).try_into::<JotraConfig>() {
            Ok(mut config) => {
                config.settle_apps();
                if diagnostics.is_empty() {
                    // The file fails as a whole while every value reads on its
                    // own, so there is no one value to leave out.
                    diagnostics.push(ConfigDiagnostic {
                        key: String::new(),
                        line: strict_error
                            .span()
                            .map_or(1, |span| line_at(text, span.start)),
                        message: strict_error.message().trim().to_string(),
                        encoding: None,
                    });
                }
                LenientConfig {
                    config,
                    diagnostics,
                }
            }
            Err(error) => {
                diagnostics.push(ConfigDiagnostic {
                    key: String::new(),
                    line: 1,
                    message: error.message().trim().to_string(),
                    encoding: None,
                });
                LenientConfig {
                    config: Self::defaults_keeping_notes_root(text),
                    diagnostics,
                }
            }
        }
    }

    fn defaults_keeping_notes_root(text: &str) -> JotraConfig {
        let mut config = JotraConfig::default();
        config.notes.root = NotesConfig::root_from_config_text(text);
        config
    }

    fn unreadable(text: &str, error: &toml::de::Error) -> LenientConfig {
        LenientConfig {
            config: Self::defaults_keeping_notes_root(text),
            diagnostics: vec![ConfigDiagnostic {
                key: String::new(),
                line: error.span().map_or(1, |span| line_at(text, span.start)),
                message: error.message().trim().to_string(),
                encoding: None,
            }],
        }
    }
}

/// Collects the paths under `path` whose value cannot be read, each with the
/// reason. A table that fails is searched child by child, so the narrowest
/// failing value is the one named; a table whose children all read alone but
/// not together is named whole.
fn find_unreadable(path: &[&str], value: &toml::Value, out: &mut Vec<(Vec<String>, String)>) {
    let Err(error) = read_alone(path, value) else {
        return;
    };
    if let toml::Value::Table(children) = value {
        let before = out.len();
        for (key, child) in children {
            let mut child_path = path.to_vec();
            child_path.push(key.as_str());
            find_unreadable(&child_path, child, out);
        }
        if out.len() > before {
            return;
        }
    }
    out.push((
        path.iter().map(|segment| (*segment).to_string()).collect(),
        error.message().trim().to_string(),
    ));
}

/// Reads a config holding `value` at `path` and nothing else.
fn read_alone(path: &[&str], value: &toml::Value) -> Result<JotraConfig, toml::de::Error> {
    let mut wrapped = value.clone();
    for segment in path.iter().rev() {
        let mut table = toml::Table::new();
        table.insert((*segment).to_string(), wrapped);
        wrapped = toml::Value::Table(table);
    }
    wrapped.try_into()
}

fn remove_path(table: &mut toml::Table, path: &[String]) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut current = table;
    for segment in parents {
        match current.get_mut(segment) {
            Some(toml::Value::Table(next)) => current = next,
            _ => return,
        }
    }
    current.remove(last);
}

/// The line of the deepest key on `path` the spanned document holds.
fn line_of_path(text: &str, root: &toml::de::DeTable<'_>, path: &[String]) -> u32 {
    let mut current = root;
    let mut line = 1;
    for segment in path {
        let Some((key, value)) = current
            .iter()
            .find(|(key, _)| key.get_ref() == segment.as_str())
        else {
            break;
        };
        line = line_at(text, key.span().start);
        match value.get_ref() {
            toml::de::DeValue::Table(next) => current = next,
            _ => break,
        }
    }
    line
}

fn line_at(text: &str, offset: usize) -> u32 {
    let end = offset.min(text.len());
    let newlines = text.as_bytes()[..end]
        .iter()
        .filter(|b| **b == b'\n')
        .count();
    u32::try_from(newlines + 1).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "[editor]\nfont_size = 20\n\n[notes]\nroot = '/Notes/Élan'\n";

    fn encoded(text: &str, label: &str) -> Vec<u8> {
        let encoding = TextEncoding::from_label(label).expect("a known encoding");
        encoding.encode(text).expect("the text fits").into_owned()
    }

    #[test]
    fn a_file_in_another_encoding_reads_as_the_defaults_on_its_notes_folder() {
        for label in ["UTF-16LE BOM", "UTF-16BE BOM", "UTF-16LE", "UTF-16BE"] {
            let bytes = encoded(TEXT, label);
            let text = ConfigText::decode(&bytes);

            let mut expected = JotraConfig::default();
            expected.notes.root = Some("/Notes/Élan".to_string());
            let read = text.parse_lenient();
            assert_eq!(read.config, expected, "{label}");
            assert_eq!(read.diagnostics.len(), 1, "{label}");
            let named = &read.diagnostics[0];
            assert_eq!((named.key.as_str(), named.line), ("", 1), "{label}");
            assert_eq!(named.encoding, TextEncoding::from_label(label));
            assert!(named.message.contains(label), "{}", named.message);

            let refused = text.parse().expect_err("not TOML");
            assert!(refused.message().contains("not UTF-8"), "{refused}");
            assert_eq!(text.into_text(), TEXT, "{label}");
        }
    }

    #[test]
    fn a_single_byte_encoding_keeps_the_folder_it_spells() {
        // Enough accented letters for the guess to have something to go on.
        let accented = format!("# Réglages préférés, créés à la main\n{TEXT}");
        let bytes = encoded(&accented, "windows-1252");
        let text = ConfigText::decode(&bytes);
        assert_eq!(text.notes_root().as_deref(), Some("/Notes/Élan"));
        let read = text.parse_lenient();
        assert!(read.diagnostics[0].encoding.is_some());
    }

    #[test]
    fn a_utf_8_file_reads_as_its_text_with_a_mark_or_without_one() {
        for label in ["UTF-8", "UTF-8 BOM"] {
            let bytes = encoded(TEXT, label);
            let text = ConfigText::decode(&bytes);
            assert_eq!(text.parse_lenient(), JotraConfig::parse_lenient(TEXT));
            assert_eq!(text.parse().unwrap(), JotraConfig::parse(TEXT).unwrap());
            assert!(text.parse_lenient().diagnostics.is_empty(), "{label}");
        }
        assert_eq!(
            ConfigText::decode(b"").parse().unwrap(),
            JotraConfig::parse("").unwrap()
        );
    }

    #[test]
    fn a_utf_8_file_with_damage_names_its_line_and_no_folder_that_lost_a_byte() {
        // Enough whole accented letters for the rest to read as UTF-8.
        let damaged = |root: &[u8]| {
            let mut bytes = "# éèàüö\n[notes]\nroot = '".as_bytes().to_vec();
            bytes.extend_from_slice(root);
            bytes.extend_from_slice(b"'\n# \xFF\n");
            bytes
        };
        let kept = damaged(b"/Notes");
        let read = ConfigText::decode(&kept).parse_lenient();
        assert_eq!(read.config.notes.root.as_deref(), Some("/Notes"));
        assert_eq!(read.diagnostics.len(), 1);
        assert_eq!(read.diagnostics[0].line, 4);
        assert_eq!(read.diagnostics[0].encoding, None);
        assert!(ConfigText::decode(&kept).parse().is_err());

        let lost = damaged(b"/Not\xFFes");
        let read = ConfigText::decode(&lost).parse_lenient();
        assert_eq!(read.config, JotraConfig::default());
        assert_eq!(read.diagnostics[0].line, 3);
    }

    #[test]
    fn a_diagnostic_carries_an_encoding_only_when_it_has_one() {
        let bytes = encoded(TEXT, "UTF-16LE BOM");
        let named = ConfigText::decode(&bytes).parse_lenient().diagnostics;
        let sent = serde_json::to_value(&named[0]).expect("serializes");
        assert_eq!(sent["encoding"], "UTF-16LE BOM");

        let named = JotraConfig::parse_lenient("[editor\n").diagnostics;
        let sent = serde_json::to_value(&named[0]).expect("serializes");
        assert!(sent.get("encoding").is_none(), "{sent}");
    }
}
