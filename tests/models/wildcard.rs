use super::matches_pattern;

fn words<'a>(alphabet: &[&'a str], depth: usize) -> Vec<Vec<&'a str>> {
    let mut result = vec![vec![]];
    let mut levels = 0..1;
    for _ in 0..depth {
        let next = result.len();
        for i in levels {
            for &symbol in alphabet {
                let mut word = result[i].clone();
                word.push(symbol);
                result.push(word);
            }
        }
        levels = next..result.len();
    }
    result
}

// Enumerate every allocation of input to a star. This specification has no
// greedy choice, retry pointer, or shared parsing code with the implementation.
fn accepts(rules: &[&str], text: &[&str], components: bool) -> bool {
    let Some((&rule, rest)) = rules.split_first() else {
        return text.is_empty();
    };
    if rule == if components { "**" } else { "*" } {
        let minimum = usize::from(components && rest.is_empty());
        return (minimum..=text.len()).any(|n| accepts(rest, &text[n..], components));
    }
    let Some((&first, remaining)) = text.split_first() else {
        return false;
    };
    let matched = match rule {
        "?" | "*" => true,
        "[!a]" => first != "a" && first.chars().count() == 1,
        "\\*" => first == "*",
        literal => first == literal,
    };
    matched && accepts(rest, remaining, components)
}

#[test]
fn matching_agrees_with_every_star_allocation_through_four_tokens() {
    let items = words(&["a", "界", "*"], 4);
    for components in [false, true] {
        let alphabet = if components {
            &["a", "界", "*", "**", "[!a]"][..]
        } else {
            &["a", "界", "*", "?", "[!a]", "\\*"][..]
        };
        let separator = if components { "/" } else { "" };
        for rule in words(alphabet, 4).into_iter().skip(1) {
            let pattern = rule.join(separator);
            let pattern = if components {
                format!("/{pattern}")
            } else {
                pattern
            };
            for text in &items[1..] {
                let path = text.join(separator);
                let expected = accepts(&rule, text, components);
                assert_eq!(
                    matches_pattern(&pattern, &path),
                    expected,
                    "{pattern:?} {path:?}"
                );
                if !components {
                    assert_eq!(matches_pattern(&pattern, &format!("sub/{path}")), expected);
                }
            }
        }
    }
}
