use color_eyre::eyre;
use indoc::{formatdoc, indoc};
use test_util::prelude::sim_assert_eq;

use crate::{Event, Reader, Syntax, Token, TokenKind};

fn observe(input: &str) -> eyre::Result<(Vec<Token>, Vec<Event>)> {
    let mut reader = Reader::default();
    let mut tokens = Vec::new();
    let mut events = Vec::new();
    let mut observer = |syntax: Syntax<'_>| {
        match syntax {
            Syntax::Token(token) => tokens.push(token.clone()),
            Syntax::Event(event) => events.push(event.clone()),
        }
        Ok(())
    };
    for character in input.chars() {
        reader.step_syntax(character, &mut observer)?;
    }
    reader.finish_syntax(&mut observer)?;
    Ok((tokens, events))
}

fn events(input: &str) -> eyre::Result<Vec<Event>> {
    let mut reader = Reader::default();
    let mut events = Vec::new();
    let mut sink = |event: &Event| {
        events.push(event.clone());
        Ok(())
    };
    for character in input.chars() {
        reader.step(character, &mut sink)?;
    }
    reader.finish(&mut sink)?;
    Ok(events)
}

#[test]
fn observed_events_equal_the_event_sink_and_tokens_arrive_in_document_order() -> eyre::Result<()> {
    let input = indoc! {"
        a: [x, {y: z}]
        b:
        - c
        - d: e
    "};
    let (tokens, observed) = observe(input)?;
    sim_assert_eq!(have: observed, want: events(input)?);
    let entries: Vec<usize> = tokens
        .iter()
        .filter(|token| token.kind == TokenKind::BlockEntry)
        .map(|token| token.start.index)
        .collect();
    sim_assert_eq!(have: entries, want: vec![18, 22]);
    let starts: Vec<usize> = tokens.iter().map(|token| token.start.index).collect();
    let mut sorted = starts.clone();
    sorted.sort_unstable();
    sim_assert_eq!(have: starts, want: sorted);
    Ok(())
}

fn observe_str(input: &str) -> Result<(Vec<Token>, Vec<Event>), crate::Error> {
    let mut reader = Reader::default();
    let mut tokens = Vec::new();
    let mut events = Vec::new();
    let mut observer = |syntax: Syntax<'_>| {
        match syntax {
            Syntax::Token(token) => tokens.push(token.clone()),
            Syntax::Event(event) => events.push(event.clone()),
        }
        Ok(())
    };
    reader.push_str_syntax(input, &mut observer)?;
    reader.finish_syntax(&mut observer)?;
    Ok((tokens, events))
}

fn observe_chars(input: &str) -> Result<(Vec<Token>, Vec<Event>), crate::Error> {
    let mut reader = Reader::default();
    let mut tokens = Vec::new();
    let mut events = Vec::new();
    let mut observer = |syntax: Syntax<'_>| {
        match syntax {
            Syntax::Token(token) => tokens.push(token.clone()),
            Syntax::Event(event) => events.push(event.clone()),
        }
        Ok(())
    };
    for character in input.chars() {
        reader.step_syntax(character, &mut observer)?;
    }
    reader.finish_syntax(&mut observer)?;
    Ok((tokens, events))
}

#[test]
fn push_str_syntax_matches_step_syntax_across_windows_boms_and_errors() {
    let long_plain = format!("a: {}\nb: |\n  line1\n  line2\n", "x".repeat(700));
    let long_comment = format!("# {}\nk: \"hello\\nworld\"\n", "c".repeat(600));
    let bom_doc = format!("\u{feff}a: {}\n---\nb: 2\n", "y".repeat(520));
    let early_end_then_ctrl = format!("a: 1\n...\n{}\x07\n", "z".repeat(100));
    let multi_utf8_boundary = format!("k: {}\u{00e9}tail\n", "a".repeat(507));
    for sample in [
        "",
        "a: 1\n",
        "\u{feff}a: 1\n",
        &long_plain,
        &long_comment,
        &bom_doc,
        &early_end_then_ctrl,
        &multi_utf8_boundary,
    ] {
        sim_assert_eq!(have: observe_str(sample), want: observe_chars(sample));
    }
}

/// Tokens, events and the first error, keeping provisional syntax delivered before the error.
type Provisional = (Vec<Token>, Vec<Event>, Option<crate::Error>);

fn provisional(input: &str, batched: bool) -> Provisional {
    let mut reader = Reader::default();
    let mut tokens = Vec::new();
    let mut events = Vec::new();
    let mut observer = |syntax: Syntax<'_>| {
        match syntax {
            Syntax::Token(token) => tokens.push(token.clone()),
            Syntax::Event(event) => events.push(event.clone()),
        }
        Ok(())
    };
    let fed = if batched {
        reader.push_str_syntax(input, &mut observer)
    } else {
        input
            .chars()
            .try_for_each(|character| reader.step_syntax(character, &mut observer))
    };
    let error = fed.and_then(|()| reader.finish_syntax(&mut observer)).err();
    (tokens, events, error)
}

/// Go fetches no stream start before the first character decodes (`scannerc.go:652-660`), so a
/// rejected first character leaves batched strings, like character steps, without syntax.
#[test]
fn push_str_syntax_scans_nothing_before_a_rejected_first_character() {
    for sample in [
        "\u{2}a: 1\n",
        "\u{0}",
        "\u{fffe}x",
        "\u{feff}\u{7}",
        "a\u{7}",
        "a: b\u{1b}",
    ] {
        sim_assert_eq!(have: provisional(sample, true), want: provisional(sample, false));
    }
}

fn strip_scalar_text(
    (mut tokens, mut events): (Vec<Token>, Vec<Event>),
) -> (Vec<Token>, Vec<Event>) {
    for token in &mut tokens {
        if let TokenKind::Scalar { value, .. } = &mut token.kind {
            value.clear();
        }
    }
    for event in &mut events {
        if let crate::EventKind::Scalar { value, .. } = &mut event.kind {
            value.clear();
        }
    }
    (tokens, events)
}

fn observe_syntax_only(input: &str) -> Result<(Vec<Token>, Vec<Event>), crate::Error> {
    let mut reader = Reader::syntax_only();
    let mut tokens = Vec::new();
    let mut events = Vec::new();
    let mut observer = |syntax: Syntax<'_>| {
        match syntax {
            Syntax::Token(token) => tokens.push(token.clone()),
            Syntax::Event(event) => events.push(event.clone()),
        }
        Ok(())
    };
    reader.push_str_syntax(input, &mut observer)?;
    reader.finish_syntax(&mut observer)?;
    Ok((tokens, events))
}

#[test]
fn syntax_only_matches_default_tokens_events_and_errors() {
    let long_block = formatdoc! {"
        plain: {v}
        block: |+
          {b}

          tail
        folded: >-
          one
          two
    ", v = "v".repeat(600), b = "b".repeat(520)};
    let quoted_doc = indoc! {r#"
        single: 'it''s
          folded   space'
        double: "line\n\t\x41\u00e9\
          next"
        anchored: &a [1, *a]
        tagged: !!str 123
    "#};
    let bad_hex = indoc! {r#"
        a: "\xZZ"
    "#};
    let bad_tab = format!("a: hello{nl}\tworld{nl}", nl = '\n');
    let bad_escape = indoc! {r#"
        a: "\q"
    "#};
    for sample in [
        "",
        "a: 1\n",
        quoted_doc,
        &long_block,
        bad_hex,
        &bad_tab,
        bad_escape,
    ] {
        let want = observe_chars(sample).map(strip_scalar_text);
        let have = observe_syntax_only(sample);
        sim_assert_eq!(have: have, want: want);
        sim_assert_eq!(
            have: crate::unmarshal(sample.as_bytes()),
            want: crate::read_document(sample.as_bytes()).map(|doc| doc.value)
        );
    }
}
