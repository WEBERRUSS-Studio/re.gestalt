// cli.rs — the stdlib-only headless pipe boundary (AW-B10).
//
// This module owns argument parsing and request planning. It does not start
// GTK, seed a clipboard, open the normal settings store or write a document.
// The binary handles process I/O and exits before the GUI startup path.

use std::io::Read;

use crate::ai::{self, AIConfig, PromptOptions};
use crate::contracts;
use crate::prompt_build::PromptSelections;
use crate::settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTarget {
    Stdout,
    Clipboard,
}

impl OutputTarget {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "stdout" => Ok(Self::Stdout),
            "clipboard" => Ok(Self::Clipboard),
            _ => Err("--output must be stdout or clipboard".to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOptions {
    pub output: OutputTarget,
    pub document_type: Option<String>,
    pub tone: Option<String>,
    pub instruction: Option<String>,
    pub model: Option<String>,
    /// Remaining length in percent. 100 is the explicit no-compression value;
    /// active compression contracts use 50 through 99.
    pub compression: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    Help,
    Run(CliOptions),
}

pub const HELP: &str = "Usage: re-gestalt --headless --output stdout|clipboard [options]\n\
\n\
Reads UTF-8 text from stdin and returns a model revision on the selected output.\n\
  --type TEXT       Document-type instruction (raw text)\n\
  --tone TEXT       Tone instruction (raw text)\n\
  --instruction TEXT  Additional transformation instruction\n\
  --model ID        Override the configured model for this request\n\
  --compression N   Remaining length percent (50-100; 100 disables compression)\n\
  --output TARGET   Required: stdout or clipboard\n\
  --help            Show this help without starting the GUI\n";

fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    let value = args
        .get(*index)
        .ok_or_else(|| format!("{flag} requires a value"))?;
    if value.starts_with("--") {
        return Err(format!("{flag} requires a value"));
    }
    Ok(value.clone())
}

fn option_value(
    args: &[String],
    index: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, String> {
    match inline {
        Some(value) => Ok(value.to_string()),
        None => take_value(args, index, flag),
    }
}

fn nonempty(value: String, flag: &str) -> Result<String, String> {
    let value = value.trim().to_string();
    if value.is_empty() {
        Err(format!("{flag} cannot be empty"))
    } else {
        Ok(value)
    }
}

/// Parse only the explicit headless surface. Unknown options are errors rather
/// than values for GIO, and output selection is mandatory for a run.
pub fn parse_headless_args(args: &[String]) -> Result<CliCommand, String> {
    let mut output = None;
    let mut document_type = None;
    let mut tone = None;
    let mut instruction = None;
    let mut model = None;
    let mut compression = None;
    let mut index = 0;
    while index < args.len() {
        let (flag, inline) = match args[index].split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (args[index].as_str(), None),
        };
        match flag {
            "--headless" if inline.is_none() => {}
            "--help" | "-h" if inline.is_none() => return Ok(CliCommand::Help),
            "--output" => {
                let value = option_value(args, &mut index, flag, inline)?;
                output = Some(OutputTarget::parse(&value)?);
            }
            "--type" => {
                let value = option_value(args, &mut index, flag, inline)?;
                document_type = Some(nonempty(value, flag)?);
            }
            "--tone" => {
                let value = option_value(args, &mut index, flag, inline)?;
                tone = Some(nonempty(value, flag)?);
            }
            "--instruction" => {
                let value = option_value(args, &mut index, flag, inline)?;
                instruction = Some(nonempty(value, flag)?);
            }
            "--model" => {
                let value = option_value(args, &mut index, flag, inline)?;
                model = Some(nonempty(value, flag)?);
            }
            "--compression" => {
                let value = option_value(args, &mut index, flag, inline)?;
                let parsed = value
                    .parse::<u8>()
                    .map_err(|_| "--compression must be an integer from 50 through 100")?;
                if !(50..=100).contains(&parsed) {
                    return Err("--compression must be an integer from 50 through 100".to_string());
                }
                compression = Some(parsed);
            }
            _ => return Err(format!("Unknown headless option: {}", args[index])),
        }
        index += 1;
    }
    let Some(output) = output else {
        return Err("--headless requires --output stdout or --output clipboard".to_string());
    };
    let has_compression_override = compression.is_some_and(|percent| percent < 100);
    if document_type.is_none()
        && tone.is_none()
        && instruction.is_none()
        && !has_compression_override
    {
        return Err(
            "Headless mode needs --type, --tone, --instruction or active --compression 50-99"
                .to_string(),
        );
    }
    Ok(CliCommand::Run(CliOptions {
        output,
        document_type,
        tone,
        instruction,
        model,
        compression,
    }))
}

impl CliOptions {
    pub fn instruction_text(&self) -> String {
        self.instruction.clone().unwrap_or_else(|| {
            "Revise the supplied text using the explicitly supplied instructions.".to_string()
        })
    }

    pub fn selections(&self) -> Result<PromptSelections, String> {
        let mut selections = PromptSelections {
            textart: self.document_type.clone(),
            tone: self.tone.clone(),
            ..Default::default()
        };
        if let Some(percent) = self.compression
            && percent < 100
        {
            selections.contract = Some(contracts::compression_contract(percent)?);
        }
        Ok(selections)
    }

    pub fn resolve_config(&self, mut config: AIConfig) -> Result<AIConfig, String> {
        if let Some(model) = &self.model {
            config.model = model.clone();
        }
        settings::validate_headless_ai_config(&config)?;
        Ok(config)
    }
}

/// Read stdin without trimming the source. Empty or whitespace-only input is
/// rejected before any model request is constructed.
pub fn read_stdin() -> Result<String, String> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|error| format!("Cannot read stdin as UTF-8: {error}"))?;
    if input.trim().is_empty() {
        return Err("Headless mode requires non-empty stdin text".to_string());
    }
    Ok(input)
}

/// Execute one explicit model round. The returned text is a proposal/output,
/// never a write to the source document. The caller chooses stdout or the
/// clipboard only after this succeeds.
pub async fn run(options: &CliOptions, input: String) -> Result<String, String> {
    let config = options.resolve_config(settings::headless_ai_config()?)?;
    let selections = options.selections()?;
    let opts = PromptOptions {
        text: input,
        prompt: options.instruction_text(),
        system_prompt: Some(
            "You are a precise text editing assistant. Return only the revised text; do not add explanations, JSON, or edit lists."
                .to_string(),
        ),
        // The resolved config already carries the explicit CLI override. Keep
        // PromptOptions.model None so there is only one model source.
        model: None,
        temperature: None,
        max_tokens: None,
        selections,
    };
    let (delta_tx, delta_rx) = std::sync::mpsc::channel();
    let result = ai::send_prompt(&config, opts, delta_tx).await;
    drop(delta_rx);
    result.map(|result| result.content)
}

/// Add exactly one trailing newline for terminal output when the model did not
/// already provide one; the text itself is otherwise unchanged.
pub fn stdout_text(content: &str) -> String {
    if content.ends_with('\n') {
        content.to_string()
    } else {
        format!("{content}\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parser_requires_explicit_output_and_rejects_unknown_options() {
        assert!(parse_headless_args(&args(&["--headless", "--type", "report"])).is_err());
        assert!(
            parse_headless_args(&args(&["--headless", "--output", "stdout", "--unknown"])).is_err()
        );
        assert!(
            parse_headless_args(&args(&[
                "--headless",
                "--output",
                "file",
                "--type",
                "report"
            ]))
            .is_err()
        );
    }

    #[test]
    fn parser_builds_raw_instruction_and_model_options() {
        let CliCommand::Run(equals_options) = parse_headless_args(&args(&[
            "--headless",
            "--output=stdout",
            "--type=github-release",
        ]))
        .unwrap() else {
            panic!("expected a run command");
        };
        assert_eq!(
            equals_options.document_type.as_deref(),
            Some("github-release")
        );
        let CliCommand::Run(options) = parse_headless_args(&args(&[
            "--headless",
            "--output",
            "stdout",
            "--type",
            "github-release",
            "--tone",
            "concise",
            "--model",
            "local-model",
            "--compression",
            "75",
        ]))
        .unwrap() else {
            panic!("expected a run command");
        };
        assert_eq!(options.output, OutputTarget::Stdout);
        assert_eq!(options.document_type.as_deref(), Some("github-release"));
        assert_eq!(options.tone.as_deref(), Some("concise"));
        assert_eq!(options.model.as_deref(), Some("local-model"));
        assert_eq!(options.compression, Some(75));
        let selections = options.selections().unwrap();
        assert_eq!(selections.textart.as_deref(), Some("github-release"));
        assert_eq!(selections.tone.as_deref(), Some("concise"));
        assert_eq!(
            selections
                .contract
                .as_ref()
                .map(|contract| contract.id.as_str()),
            Some("compress-75")
        );
    }

    #[test]
    fn compression_hundred_is_a_noop_and_invalid_values_fail() {
        let CliCommand::Run(options) = parse_headless_args(&args(&[
            "--output",
            "clipboard",
            "--compression",
            "100",
            "--instruction",
            "Correct grammar",
        ]))
        .unwrap() else {
            panic!("expected a run command");
        };
        assert!(options.selections().unwrap().contract.is_none());
        assert!(
            parse_headless_args(&args(&["--output", "stdout", "--compression", "100"])).is_err()
        );
        assert!(
            parse_headless_args(&args(&[
                "--output",
                "stdout",
                "--compression",
                "100",
                "--instruction",
                "Correct grammar",
            ]))
            .is_ok()
        );
        assert!(
            parse_headless_args(&args(&["--output", "stdout", "--compression", "49"])).is_err()
        );
    }

    #[test]
    fn help_does_not_require_a_run() {
        assert_eq!(
            parse_headless_args(&args(&["--headless", "--help"])).unwrap(),
            CliCommand::Help
        );
    }

    #[test]
    fn stdout_newline_does_not_rewrite_content() {
        assert_eq!(stdout_text("answer"), "answer\n");
        assert_eq!(stdout_text("answer\n"), "answer\n");
        assert_eq!(stdout_text(""), "\n");
    }
}
