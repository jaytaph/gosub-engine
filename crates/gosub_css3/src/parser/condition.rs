use crate::node::{FeatureKind, Node, NodeType};
use crate::tokenizer::TokenType;
use crate::Css3;
use gosub_shared::errors::CssError;
use gosub_shared::errors::CssResult;

impl Css3<'_> {
    pub fn parse_condition(&mut self, kind: FeatureKind) -> CssResult<Node> {
        log::trace!("parse_condition");

        let loc = self.tokenizer.current_location();

        let mut list = Vec::new();

        loop {
            let t = self.consume_any()?;
            match t.token_type {
                TokenType::Comment(_) | TokenType::Whitespace(_) => {
                    // skip
                    continue;
                }
                TokenType::Url(url) => {
                    list.push(Node::new(NodeType::Url { url }, t.location));
                }
                TokenType::Ident(ident) => {
                    list.push(Node::new(NodeType::Ident { value: ident }, t.location));
                }
                TokenType::LParen => {
                    self.tokenizer.reconsume(t);

                    let term = match kind {
                        FeatureKind::Media => self.parse_media_feature_or_range(kind.clone()),
                        FeatureKind::Container => self.parse_media_feature_or_range(kind.clone()),
                        FeatureKind::Supports => {
                            return Err(CssError::with_location(
                                "supports conditions not yet implemented",
                                self.tokenizer.current_location(),
                            ))
                        }
                    };

                    // One unreadable term makes the whole condition unreadable: a media query
                    // becomes `not all`, a container rule is dropped.
                    list.push(term?);
                }
                TokenType::Function(_) => {
                    let term = self.parse_feature_function(kind.clone())?;
                    list.push(term);
                }
                _ => {
                    self.tokenizer.reconsume(t);
                    break;
                }
            }
        }

        if list.is_empty() {
            return Err(CssError::with_location("Expected condition", loc));
        }

        Ok(Node::new(NodeType::Condition { list }, loc))
    }
}

#[cfg(test)]
mod tests {
    use crate::media_query::{MediaEnvironment, MediaQueryList};
    use crate::{Css3, CssOrigin};
    use gosub_shared::config::ParserConfig;

    /// How many rules are left when `css` is parsed with error recovery, as a page's sheet is.
    fn rules_kept(css: &str) -> usize {
        let config = ParserConfig {
            ignore_errors: true,
            ..Default::default()
        };
        Css3::parse_str(css, config, CssOrigin::Author, "test.css").map_or(0, |sheet| sheet.rules.len())
    }

    /// Any number of unreadable terms is one query that never matches, and takes no stack per
    /// term.
    #[test]
    fn a_long_run_of_unreadable_terms_is_one_unreadable_query() {
        let env = MediaEnvironment::default();
        for term in ["(,)", "(a b)"] {
            let query = term.repeat(10_000);

            let css = format!("@media {query} {{ a {{ color: red; }} }} b {{ color: blue; }}");
            let sheet = Css3::parse_str(&css, ParserConfig::default(), CssOrigin::Author, "test.css").expect("parses");
            let applied: Vec<bool> = sheet.rules.iter().map(|rule| rule.media_matches(&env)).collect();
            assert_eq!(applied, [false, true], "{term}");

            assert!(!MediaQueryList::parse(&query).expect("a list").matches(&env), "{term}");
            assert!(MediaQueryList::parse_condition(&query).is_none(), "{term}");

            let css = format!("@container {query} {{ a {{ color: red; }} }} b {{ color: blue; }}");
            assert_eq!(rules_kept(&css), 1, "{term}");
        }
    }

    /// A `@container` rule with an unreadable term is dropped, block and all; the next one stays.
    #[test]
    fn an_unreadable_container_term_drops_only_its_rule() {
        for prelude in ["(,)", "(,)(min-width: 1px)", "card (min-width: 1px) and (a b)"] {
            let css = format!("@container {prelude} {{ a {{ color: red; }} }} b {{ color: blue; }}");
            assert_eq!(rules_kept(&css), 1, "{prelude}");
        }
        // A `(` that stays open takes the rest of the sheet.
        assert_eq!(rules_kept("w {} @container (,) ( { x {} } y {} z {}"), 1);
    }
}
