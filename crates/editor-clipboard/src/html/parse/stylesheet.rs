use crate::html::parse::shorthand::expand_shorthands;
use cssparser::{
    AtRuleParser, CowRcStr, DeclarationParser, ParseError, Parser, ParserInput, ParserState,
    QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, StyleSheetParser, parse_important,
};
use scraper::Html;
use scraper::selector::{Parser as ScraperParser, Simple};
use selectors::SelectorList;
use selectors::matching::{
    MatchingContext, MatchingForInvalidation, MatchingMode, NeedsSelectorFlags, QuirksMode,
    SelectorCaches, matches_selector,
};
use selectors::parser::{Component, ParseRelative, Selector as SelectorsSelector};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct Declaration {
    pub property: String,
    pub value: String,
    pub important: bool,
}

struct Rule {
    selector: SelectorsSelector<Simple>,
    declarations: Vec<Declaration>,
    source_order: u32,
}

#[derive(Default)]
pub struct ComputedStylesheet {
    rules: Vec<Rule>,
    // Rules indexed by their subject (rightmost) selector, so an element only
    // tests rules that can possibly match it instead of all of them.
    by_id: HashMap<String, Vec<usize>>,
    by_class: HashMap<String, Vec<usize>>,
    by_tag: HashMap<String, Vec<usize>>,
    // Subject has no id/class/tag key (universal, attribute- or pseudo-only):
    // no way to prune, so these are tested against every element.
    unkeyed: Vec<usize>,
}

enum SubjectKey {
    Id(String),
    Class(String),
    Tag(String),
}

// Extract a necessary condition for the subject compound to match: an id, else a
// class, else a tag. `None` when the subject can't be keyed (universal, or only
// attribute/pseudo simple selectors) — such rules must always be tested. A type
// selector is keyed only when written lowercase; a case-preserving name (SVG /
// MathML foreign content) is left unkeyed, since the matcher compares it raw
// against `el.name()` and a lowercased bucket key would never be found.
fn subject_key(sel: &SelectorsSelector<Simple>) -> Option<SubjectKey> {
    let mut class: Option<&str> = None;
    let mut tag: Option<&str> = None;
    for comp in sel.iter() {
        match comp {
            Component::ID(v) => return Some(SubjectKey::Id(v.0.to_string())),
            Component::Class(v) if class.is_none() => class = Some(v.0.as_ref()),
            Component::LocalName(ln) if ln.name.0 == ln.lower_name.0 => {
                tag = Some(ln.lower_name.0.as_ref())
            }
            _ => {}
        }
    }
    class
        .map(|c| SubjectKey::Class(c.to_string()))
        .or_else(|| tag.map(|t| SubjectKey::Tag(t.to_string())))
}

impl ComputedStylesheet {
    pub fn from_html(doc: &Html) -> Self {
        let style_sel = scraper::Selector::parse("style").expect("style selector");
        let mut rules: Vec<Rule> = vec![];
        let mut order: u32 = 0;
        for style_elem in doc.select(&style_sel) {
            let text: String = style_elem.text().collect();
            for (sel_str, mut decls) in parse_stylesheet_text(&text) {
                expand_shorthands(&mut decls);

                let mut input = ParserInput::new(&sel_str);
                let mut parser = Parser::new(&mut input);
                let Ok(list) =
                    SelectorList::<Simple>::parse(&ScraperParser, &mut parser, ParseRelative::No)
                else {
                    continue;
                };
                for selector in list.slice() {
                    rules.push(Rule {
                        selector: selector.clone(),
                        declarations: decls.clone(),
                        source_order: order,
                    });
                    order += 1;
                }
            }
        }
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_class: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_tag: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unkeyed: Vec<usize> = vec![];
        for (idx, rule) in rules.iter().enumerate() {
            match subject_key(&rule.selector) {
                Some(SubjectKey::Id(s)) => by_id.entry(s).or_default().push(idx),
                Some(SubjectKey::Class(s)) => by_class.entry(s).or_default().push(idx),
                Some(SubjectKey::Tag(s)) => by_tag.entry(s).or_default().push(idx),
                None => unkeyed.push(idx),
            }
        }
        Self {
            rules,
            by_id,
            by_class,
            by_tag,
            unkeyed,
        }
    }

    // `caches` is a scratch memo reused across the whole paste; the caller owns
    // one and threads it through the walk so matches don't reallocate it per rule.
    pub fn matched_for(
        &self,
        elem: &scraper::ElementRef<'_>,
        caches: &mut SelectorCaches,
    ) -> Vec<Declaration> {
        let el = elem.value();
        let mut candidates: Vec<usize> = vec![];
        if let Some(id) = el.id()
            && let Some(v) = self.by_id.get(id)
        {
            candidates.extend_from_slice(v);
        }
        for class in el.classes() {
            if let Some(v) = self.by_class.get(class) {
                candidates.extend_from_slice(v);
            }
        }
        if let Some(v) = self.by_tag.get(el.name()) {
            candidates.extend_from_slice(v);
        }
        candidates.extend_from_slice(&self.unkeyed);

        let mut matched: Vec<&Rule> = candidates
            .iter()
            .map(|&i| &self.rules[i])
            .filter(|r| matches_one(&r.selector, elem, caches))
            .collect();
        matched.sort_by(|a, b| {
            b.selector
                .specificity()
                .cmp(&a.selector.specificity())
                .then_with(|| b.source_order.cmp(&a.source_order))
        });
        let mut out: Vec<Declaration> = vec![];
        for rule in matched {
            for decl in &rule.declarations {
                if decl.important {
                    continue;
                }
                if !out.iter().any(|o| o.property == decl.property) {
                    out.push(decl.clone());
                }
            }
        }
        out
    }
}

fn matches_one(
    sel: &SelectorsSelector<Simple>,
    elem: &scraper::ElementRef<'_>,
    caches: &mut SelectorCaches,
) -> bool {
    let mut ctx = MatchingContext::<Simple>::new(
        MatchingMode::Normal,
        None,
        caches,
        QuirksMode::NoQuirks,
        NeedsSelectorFlags::No,
        MatchingForInvalidation::No,
    );
    matches_selector(sel, 0, None, elem, &mut ctx)
}

pub fn parse_inline_style(style: &str) -> Vec<Declaration> {
    let mut input = ParserInput::new(style);
    let mut parser = Parser::new(&mut input);
    let mut decl_parser = DeclParser;
    let iter: RuleBodyParser<'_, '_, '_, _, Declaration, ()> =
        RuleBodyParser::new(&mut parser, &mut decl_parser);
    let mut out: Vec<Declaration> = vec![];
    for d in iter.flatten() {
        if d.important {
            continue;
        }
        if let Some(existing) = out
            .iter_mut()
            .find(|x: &&mut Declaration| x.property == d.property)
        {
            *existing = d;
        } else {
            out.push(d);
        }
    }
    expand_shorthands(&mut out);
    out
}

fn parse_stylesheet_text(text: &str) -> Vec<(String, Vec<Declaration>)> {
    let mut input = ParserInput::new(text);
    let mut parser = Parser::new(&mut input);
    let mut rp = RulesetParser;
    let iter = StyleSheetParser::new(&mut parser, &mut rp);
    let mut out = vec![];
    for rule in iter.flatten() {
        out.push(rule);
    }
    out
}

struct RulesetParser;

impl<'i> QualifiedRuleParser<'i> for RulesetParser {
    type Prelude = String;
    type QualifiedRule = (String, Vec<Declaration>);
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        let start = input.position();
        while input.next_including_whitespace_and_comments().is_ok() {}
        Ok(input.slice_from(start).trim().to_string())
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::QualifiedRule, ParseError<'i, Self::Error>> {
        let mut decl_parser = DeclParser;
        let iter: RuleBodyParser<'_, '_, '_, _, Declaration, ()> =
            RuleBodyParser::new(input, &mut decl_parser);
        let mut decls: Vec<Declaration> = vec![];
        for d in iter.flatten() {
            if let Some(existing) = decls
                .iter_mut()
                .find(|x: &&mut Declaration| x.property == d.property)
            {
                *existing = d;
            } else {
                decls.push(d);
            }
        }
        Ok((prelude, decls))
    }
}

impl<'i> AtRuleParser<'i> for RulesetParser {
    type Prelude = ();
    type AtRule = (String, Vec<Declaration>);
    type Error = ();
}

struct DeclParser;

impl<'i> DeclarationParser<'i> for DeclParser {
    type Declaration = Declaration;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _decl_start: &ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        let value_start = input.position();
        let mut important_at: Option<cssparser::SourcePosition> = None;
        loop {
            let before = input.position();
            if input.try_parse(parse_important).is_ok() {
                important_at = Some(before);
                break;
            }
            if input.next_including_whitespace_and_comments().is_err() {
                break;
            }
        }

        let raw = match important_at {
            Some(end) => input.slice(value_start..end).trim().to_string(),
            None => input.slice_from(value_start).trim().to_string(),
        };

        Ok(Declaration {
            property: name.to_string().to_lowercase(),
            value: raw,
            important: important_at.is_some(),
        })
    }
}

impl<'i> AtRuleParser<'i> for DeclParser {
    type Prelude = ();
    type AtRule = Declaration;
    type Error = ();
}

impl<'i> QualifiedRuleParser<'i> for DeclParser {
    type Prelude = ();
    type QualifiedRule = Declaration;
    type Error = ();
}

impl<'i> RuleBodyItemParser<'i, Declaration, ()> for DeclParser {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scraper::Selector;

    fn matched(s: &ComputedStylesheet, e: &scraper::ElementRef<'_>) -> Vec<Declaration> {
        s.matched_for(e, &mut SelectorCaches::default())
    }

    #[test]
    fn tag_selector() {
        let html = r#"<style>p { color: red; }</style><p>x</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p = doc.select(&Selector::parse("p").unwrap()).next().unwrap();
        let d = matched(&s, &p);
        assert!(d.iter().any(|x| x.property == "color" && x.value == "red"));
    }

    #[test]
    fn class_selector() {
        let html = r#"<style>.foo { color: red; }</style><p class="foo">x</p><p>y</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p_sel = Selector::parse("p").unwrap();
        let mut it = doc.select(&p_sel);
        let with_class = it.next().unwrap();
        let without = it.next().unwrap();
        assert!(
            matched(&s, &with_class)
                .iter()
                .any(|x| x.property == "color")
        );
        assert!(matched(&s, &without).is_empty());
    }

    #[test]
    fn id_selector() {
        let html = r#"<style>#x { color: red; }</style><p id="x">a</p><p>b</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p_sel = Selector::parse("p").unwrap();
        let mut it = doc.select(&p_sel);
        let with_id = it.next().unwrap();
        let without = it.next().unwrap();
        assert!(matched(&s, &with_id).iter().any(|x| x.property == "color"));
        assert!(matched(&s, &without).is_empty());
    }

    #[test]
    fn compound_selector() {
        let html = r#"<style>p.c { color: red; }</style><p>plain</p><p class="c">classed</p><div class="c">div</div>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p_sel = Selector::parse("p").unwrap();
        let mut p_it = doc.select(&p_sel);
        let p_plain = p_it.next().unwrap();
        let p_classed = p_it.next().unwrap();
        let div_sel = Selector::parse("div").unwrap();
        let div_classed = doc.select(&div_sel).next().unwrap();
        assert!(
            matched(&s, &p_classed)
                .iter()
                .any(|x| x.property == "color")
        );
        assert!(matched(&s, &p_plain).is_empty());
        assert!(matched(&s, &div_classed).is_empty());
    }

    #[test]
    fn descendant_combinator() {
        let html = r#"<style>div p { color: red; }</style><div><p>nested</p></div><p>top</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p_sel = Selector::parse("p").unwrap();
        let mut it = doc.select(&p_sel);
        let nested = it.next().unwrap();
        let top = it.next().unwrap();
        assert!(matched(&s, &nested).iter().any(|x| x.property == "color"));
        assert!(matched(&s, &top).is_empty());
    }

    #[test]
    fn important_excluded() {
        let html = r#"<style>p { color: red !important; }</style><p>x</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p = doc.select(&Selector::parse("p").unwrap()).next().unwrap();
        let d = matched(&s, &p);
        assert!(
            d.iter().find(|x| x.property == "color").is_none(),
            "!important declaration should be skipped"
        );
    }

    #[test]
    fn specificity_class_beats_tag() {
        let html = r#"<style>p { color: blue; } .c { color: red; }</style><p class="c">x</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p = doc.select(&Selector::parse("p").unwrap()).next().unwrap();
        let d = matched(&s, &p);
        assert_eq!(
            d.iter().find(|x| x.property == "color").unwrap().value,
            "red"
        );
    }

    #[test]
    fn comma_group_expanded() {
        let html = r#"<style>h1, p { color: red; }</style><h1>a</h1><p>b</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let h1 = doc.select(&Selector::parse("h1").unwrap()).next().unwrap();
        let p = doc.select(&Selector::parse("p").unwrap()).next().unwrap();
        assert!(matched(&s, &h1).iter().any(|x| x.property == "color"));
        assert!(matched(&s, &p).iter().any(|x| x.property == "color"));
    }

    #[test]
    fn child_combinator() {
        let html = r#"<style>div > p { color: red; }</style><div><p>a</p></div><div><span><p>b</p></span></div>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p_sel = Selector::parse("p").unwrap();
        let mut it = doc.select(&p_sel);
        let direct = it.next().unwrap();
        let indirect = it.next().unwrap();
        assert!(matched(&s, &direct).iter().any(|x| x.property == "color"));
        assert!(matched(&s, &indirect).is_empty());
    }

    #[test]
    fn at_rule_skipped() {
        let html = r#"<style>@media (max-width:100px) { p { color: red; } } p { color: blue; }</style><p>x</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p = doc.select(&Selector::parse("p").unwrap()).next().unwrap();
        assert_eq!(
            matched(&s, &p)
                .iter()
                .find(|x| x.property == "color")
                .unwrap()
                .value,
            "blue"
        );
    }

    #[test]
    fn inline_parse_drops_important() {
        let d = parse_inline_style("color: red !important; font-size: 16px");
        assert!(d.iter().find(|x| x.property == "color").is_none());
        assert!(d.iter().any(|x| x.property == "font-size"));
    }

    #[test]
    fn important_quoted_string_false_positive_avoided() {
        let html = r#"<style>p { font-family: "foo !important", serif; }</style><p>x</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p = doc.select(&Selector::parse("p").unwrap()).next().unwrap();
        let d = matched(&s, &p);
        let ff = d
            .iter()
            .find(|x| x.property == "font-family")
            .expect("font-family present");
        assert!(
            ff.value.contains("foo !important"),
            "quoted !important should remain in value, got: {:?}",
            ff.value
        );
    }

    #[test]
    fn unkeyed_attribute_subject_still_matches() {
        // `[data-x]` subject has no id/class/tag key, so it lands in the unkeyed
        // bucket and must be tested against every element rather than pruned.
        let html = r#"<style>[data-x] { color: red; }</style><p data-x>a</p><p>b</p>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let p_sel = Selector::parse("p").unwrap();
        let mut it = doc.select(&p_sel);
        let with = it.next().unwrap();
        let without = it.next().unwrap();
        assert!(matched(&s, &with).iter().any(|x| x.property == "color"));
        assert!(matched(&s, &without).is_empty());
    }

    #[test]
    fn case_preserving_foreign_type_selector_still_matches() {
        // Foreign (SVG) element names are case-preserving, so keying a `clipPath`
        // rule by its lowercased name would never match `el.name()`. It must fall
        // to the unkeyed bucket and still match a <clipPath> element.
        let html = r#"<svg><style>clipPath { color: red; }</style><clipPath></clipPath></svg>"#;
        let doc = Html::parse_fragment(html);
        let s = ComputedStylesheet::from_html(&doc);
        let el = doc
            .select(&Selector::parse("clipPath").unwrap())
            .next()
            .expect("clipPath element present");
        assert!(matched(&s, &el).iter().any(|x| x.property == "color"));
    }
}
