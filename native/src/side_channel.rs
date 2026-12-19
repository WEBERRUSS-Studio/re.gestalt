// side_channel.rs — ephemeral /btw questions (AW-B02).
//
// A /btw round is a transient answer surface, not a document edit and not a
// persistent thread turn. The parser is deliberately small: the caller must
// use `EphemeralQuestion` for the request and must not call the persistent
// history recorder for its answer. `persist_answer` is the explicit opt-in
// for adding an answer to the draft later.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EphemeralQuestion {
    pub question: String,
    pub context: String,
}

impl EphemeralQuestion {
    /// The request uses no persistent history. The context is the current
    /// document/selection snapshot supplied by the caller.
    pub fn new(question: String, context: String) -> Self {
        Self { question, context }
    }

    pub fn history(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// Parse `/btw question` only when the command is a complete slash token.
/// `/btwx` and a bare `/btw` remain ordinary input rather than being silently
/// routed to a different AI contract.
pub fn parse_btw(input: &str, context: &str) -> Option<EphemeralQuestion> {
    let rest = input.strip_prefix("/btw")?;
    if rest.chars().next().is_some_and(|ch| !ch.is_whitespace()) {
        return None;
    }
    let question = rest.trim();
    if question.is_empty() {
        return None;
    }
    Some(EphemeralQuestion::new(
        question.to_string(),
        context.to_string(),
    ))
}

/// The only persistence opt-in for an ephemeral answer. An empty answer is
/// never inserted; without the explicit flag the answer remains transient.
pub fn persist_answer(answer: &str, explicitly_add: bool) -> Option<String> {
    if explicitly_add && !answer.trim().is_empty() {
        Some(answer.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btw_parses_a_complete_command_and_keeps_context_separate() {
        let question = parse_btw("/btw why is this direct?", "current text").unwrap();
        assert_eq!(question.question, "why is this direct?");
        assert_eq!(question.context, "current text");
        assert!(question.history().is_empty());
    }

    #[test]
    fn lookalike_commands_are_not_rerouted() {
        assert!(parse_btw("/btwx hello", "text").is_none());
        assert!(parse_btw("/btw", "text").is_none());
        assert!(parse_btw("please /btw hello", "text").is_none());
    }

    #[test]
    fn answers_are_transient_unless_explicitly_added() {
        assert_eq!(persist_answer("an answer", false), None);
        assert_eq!(
            persist_answer("an answer", true),
            Some("an answer".to_string())
        );
        assert_eq!(persist_answer("  ", true), None);
    }
}
