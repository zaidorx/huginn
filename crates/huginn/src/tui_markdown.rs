//! Render markdown into styled ratatui lines — the agent's answers (and any
//! markdown a tool emits) show with headings, fenced code blocks, lists, tables,
//! and inline emphasis instead of as a flat wall of text. Ported from Muninn's
//! TUI; for a *coding* agent the fenced-code-block rendering is the big win.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

/// Base style for agent text.
const BODY_STYLE: Style = Style::new().fg(Color::White);

/// Convert markdown text into styled ratatui lines with a 2-space indent.
pub fn render_markdown(text: &str) -> Vec<Line<'static>> {
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let parser = Parser::new_ext(text, options);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut current_spans: Vec<Span<'static>> = Vec::new();

    // Style stack for nested inline formatting.
    let mut style_stack: Vec<Style> = vec![BODY_STYLE];
    let mut in_code_block = false;
    let mut code_block_buf: Vec<String> = Vec::new();
    let mut code_lang;
    let mut list_depth: usize = 0;
    let mut list_counters: Vec<Option<u64>> = Vec::new(); // None = unordered, Some(n) = ordered
    let mut in_heading = false;
    let mut in_block_quote = false;

    for event in parser {
        match event {
            // --- Block-level events ---
            Event::Start(Tag::Heading { level, .. }) => {
                flush_line(&mut lines, &mut current_spans);
                in_heading = true;
                let heading_style = match level {
                    HeadingLevel::H1 => Style::new()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    HeadingLevel::H2 => Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                    HeadingLevel::H3 => Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
                    _ => Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
                };
                let prefix = match level {
                    HeadingLevel::H1 => "# ",
                    HeadingLevel::H2 => "## ",
                    HeadingLevel::H3 => "### ",
                    HeadingLevel::H4 => "#### ",
                    HeadingLevel::H5 => "##### ",
                    HeadingLevel::H6 => "###### ",
                };
                current_spans.push(Span::styled(format!("  {prefix}"), heading_style));
                style_stack.push(heading_style);
            }
            Event::End(TagEnd::Heading(_)) => {
                style_stack.pop();
                in_heading = false;
                flush_line(&mut lines, &mut current_spans);
            }

            Event::Start(Tag::Paragraph) => {
                if !in_heading {
                    flush_line(&mut lines, &mut current_spans);
                }
            }
            Event::End(TagEnd::Paragraph) => {
                flush_line(&mut lines, &mut current_spans);
                if !in_heading && list_depth == 0 {
                    lines.push(Line::from(""));
                }
            }

            Event::Start(Tag::CodeBlock(kind)) => {
                flush_line(&mut lines, &mut current_spans);
                in_code_block = true;
                code_block_buf.clear();
                code_lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                let header = if code_lang.is_empty() {
                    "  ┌─ code ─".to_string()
                } else {
                    format!("  ┌─ {code_lang} ─")
                };
                lines.push(Line::from(Span::styled(header, Style::new().fg(Color::DarkGray))));
            }
            Event::End(TagEnd::CodeBlock) => {
                for code_line in &code_block_buf {
                    lines.push(Line::from(Span::styled(
                        format!("  │ {code_line}"),
                        Style::new().fg(Color::Yellow),
                    )));
                }
                lines.push(Line::from(Span::styled("  └──", Style::new().fg(Color::DarkGray))));
                in_code_block = false;
                code_block_buf.clear();
            }

            Event::Start(Tag::BlockQuote(_)) => {
                flush_line(&mut lines, &mut current_spans);
                in_block_quote = true;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                in_block_quote = false;
                flush_line(&mut lines, &mut current_spans);
            }

            Event::Start(Tag::List(start)) => {
                if list_depth == 0 {
                    flush_line(&mut lines, &mut current_spans);
                }
                list_depth += 1;
                list_counters.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                list_depth = list_depth.saturating_sub(1);
                list_counters.pop();
                if list_depth == 0 {
                    lines.push(Line::from(""));
                }
            }

            Event::Start(Tag::Item) => {
                flush_line(&mut lines, &mut current_spans);
                let indent = "  ".repeat(list_depth);
                let bullet = match list_counters.last() {
                    Some(Some(n)) => {
                        let num = *n;
                        if let Some(counter) = list_counters.last_mut() {
                            *counter = Some(num + 1);
                        }
                        format!("{indent}  {num}. ")
                    }
                    _ => format!("{indent}  - "),
                };
                current_spans.push(Span::styled(bullet, Style::new().fg(Color::DarkGray)));
            }
            Event::End(TagEnd::Item) => {
                flush_line(&mut lines, &mut current_spans);
            }

            Event::Start(Tag::HtmlBlock) | Event::End(TagEnd::HtmlBlock) => {}

            Event::Start(Tag::Table(_)) => {
                flush_line(&mut lines, &mut current_spans);
            }
            Event::End(TagEnd::Table) => {
                lines.push(Line::from(""));
            }
            Event::Start(Tag::TableHead) | Event::End(TagEnd::TableHead) => {}
            Event::Start(Tag::TableRow) => {
                flush_line(&mut lines, &mut current_spans);
                current_spans.push(Span::styled("  │ ", Style::new().fg(Color::DarkGray)));
            }
            Event::End(TagEnd::TableRow) => {
                flush_line(&mut lines, &mut current_spans);
            }
            Event::Start(Tag::TableCell) => {}
            Event::End(TagEnd::TableCell) => {
                current_spans.push(Span::styled(" │ ", Style::new().fg(Color::DarkGray)));
            }

            // --- Inline formatting ---
            Event::Start(Tag::Strong) => {
                let s = current_style(&style_stack).add_modifier(Modifier::BOLD);
                style_stack.push(s);
            }
            Event::End(TagEnd::Strong) => {
                style_stack.pop();
            }

            Event::Start(Tag::Emphasis) => {
                let s = current_style(&style_stack).add_modifier(Modifier::ITALIC);
                style_stack.push(s);
            }
            Event::End(TagEnd::Emphasis) => {
                style_stack.pop();
            }

            Event::Start(Tag::Strikethrough) => {
                let s = current_style(&style_stack).add_modifier(Modifier::CROSSED_OUT);
                style_stack.push(s);
            }
            Event::End(TagEnd::Strikethrough) => {
                style_stack.pop();
            }

            Event::Start(Tag::Link { .. }) => {
                let s = Style::new().fg(Color::Blue).add_modifier(Modifier::UNDERLINED);
                style_stack.push(s);
            }
            Event::End(TagEnd::Link) => {
                style_stack.pop();
            }

            Event::Code(code) => {
                current_spans.push(Span::styled(
                    format!(" {code} "),
                    Style::new().fg(Color::Yellow).bg(Color::DarkGray),
                ));
            }

            // --- Text content ---
            Event::Text(text) => {
                if in_code_block {
                    for line in text.lines() {
                        code_block_buf.push(line.to_string());
                    }
                } else if in_block_quote {
                    for line in text.lines() {
                        flush_line(&mut lines, &mut current_spans);
                        current_spans.push(Span::styled("  │ ", Style::new().fg(Color::Green)));
                        current_spans.push(Span::styled(
                            line.to_string(),
                            Style::new().fg(Color::Green).add_modifier(Modifier::ITALIC),
                        ));
                    }
                } else {
                    let style = current_style(&style_stack);
                    let mut first = true;
                    for line in text.split('\n') {
                        if !first {
                            flush_line(&mut lines, &mut current_spans);
                        }
                        if first && current_spans.is_empty() && list_depth == 0 && !in_heading {
                            current_spans.push(Span::styled("  ", BODY_STYLE));
                        }
                        if !line.is_empty() {
                            current_spans.push(Span::styled(line.to_string(), style));
                        }
                        first = false;
                    }
                }
            }

            Event::SoftBreak => {
                current_spans.push(Span::raw(" "));
            }
            Event::HardBreak => {
                flush_line(&mut lines, &mut current_spans);
            }

            Event::Rule => {
                flush_line(&mut lines, &mut current_spans);
                lines.push(Line::from(Span::styled(
                    "  ────────────────────────────────",
                    Style::new().fg(Color::DarkGray),
                )));
                lines.push(Line::from(""));
            }

            _ => {}
        }
    }

    flush_line(&mut lines, &mut current_spans);

    // Remove trailing empty lines.
    while lines
        .last()
        .is_some_and(|l| l.spans.is_empty() || (l.spans.len() == 1 && l.spans[0].content.is_empty()))
    {
        lines.pop();
    }

    lines
}

fn current_style(stack: &[Style]) -> Style {
    stack.last().copied().unwrap_or(BODY_STYLE)
}

fn flush_line(lines: &mut Vec<Line<'static>>, spans: &mut Vec<Span<'static>>) {
    if !spans.is_empty() {
        lines.push(Line::from(std::mem::take(spans)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_plain_text_with_indent() {
        let lines = render_markdown("hello world");
        assert_eq!(lines.len(), 1);
        let text: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "  hello world");
    }

    #[test]
    fn fenced_code_block_gets_a_box() {
        let lines = render_markdown("```rust\nfn main() {}\n```");
        let rendered: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(rendered.iter().any(|l: &String| l.contains("┌─ rust")));
        assert!(rendered.iter().any(|l: &String| l.contains("│ fn main() {}")));
        assert!(rendered.iter().any(|l: &String| l.contains("└──")));
    }

    #[test]
    fn unordered_list_bullets() {
        let lines = render_markdown("- one\n- two");
        let joined: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert!(joined.contains("- one"));
        assert!(joined.contains("- two"));
    }
}
