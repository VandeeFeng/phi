use crate::commands::{CommandArgument, SlashCommand, SlashCommandSource};

pub(super) fn preferred_highlight<'a>(
    values: impl IntoIterator<Item = &'a str>,
    query: &str,
) -> usize {
    if query.is_empty() {
        return 0;
    }
    let mut prefix = None;
    for (index, value) in values.into_iter().enumerate() {
        if value == query {
            return index;
        }
        if prefix.is_none() && value.starts_with(query) {
            prefix = Some(index);
        }
    }
    prefix.unwrap_or(0)
}

pub(super) fn matching_commands<'a>(
    commands: &'a [SlashCommand],
    prefix: &str,
) -> Vec<&'a SlashCommand> {
    if prefix.is_empty() {
        return commands.iter().collect();
    }
    let prefix = prefix.to_lowercase();
    let mut matches = commands
        .iter()
        .filter_map(|command| {
            let source = match command.source {
                SlashCommandSource::Builtin => 0,
                SlashCommandSource::User => 1,
                SlashCommandSource::Extension => 2,
            };
            let name = command.name.as_str();
            let bare_name = name.strip_prefix("skill:").unwrap_or(name);
            let rank = slash_match_key(bare_name, &prefix)
                .map(|key| (false, key))
                .or_else(|| {
                    if bare_name == name {
                        return None;
                    }
                    slash_match_key(name, &prefix).map(|key| (true, key))
                })?;
            Some(((source, rank), command))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|(key, _)| *key);
    matches.into_iter().map(|(_, command)| command).collect()
}

fn slash_match_key<'a>(name: &'a str, prefix: &str) -> Option<(u8, i64, usize, &'a str)> {
    let lower_name = name.to_lowercase();
    if lower_name == prefix {
        return Some((0, 0, name.len(), name));
    }
    if lower_name.starts_with(prefix) {
        return Some((1, 0, name.len(), name));
    }
    if let Some(index) = lower_name.find(prefix) {
        return Some((2, index as i64, name.len(), name));
    }
    fuzzy_match(&lower_name, prefix).map(|score| (3, score, name.len(), name))
}

pub(super) fn matching_arguments<'a>(
    arguments: &'a [CommandArgument],
    query: &str,
) -> Vec<&'a CommandArgument> {
    if query.is_empty() {
        return arguments.iter().collect();
    }
    let query = query.to_lowercase();
    let mut matches = arguments
        .iter()
        .filter_map(|argument| {
            let key = std::iter::once(argument.value.as_str())
                .chain(argument.alias.as_deref())
                .filter_map(|value| {
                    let name = value.to_lowercase();
                    let rank = if name == query {
                        0
                    } else if name.starts_with(&query) {
                        1
                    } else {
                        2
                    };
                    fuzzy_match(&name, &query).map(|score| (rank, score, value.len()))
                })
                .min()?;
            Some((key, argument))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|(key, _)| *key);
    matches.into_iter().map(|(_, argument)| argument).collect()
}

// Pi's weights are scaled by ten to keep scores sortable as integers.
const CONSECUTIVE_BONUS: i64 = 50;
const GAP_PENALTY: i64 = 20;
const BOUNDARY_BONUS: i64 = 100;
const EXACT_BONUS: i64 = 1000;
const SWAPPED_GROUP_PENALTY: i64 = 50;

pub(super) fn fuzzy_match(lower_name: &str, lower_query: &str) -> Option<i64> {
    let name: Vec<_> = lower_name.chars().collect();
    let mut query: Vec<_> = lower_query.chars().collect();
    if let Some(score) = match_query(&name, &query) {
        return Some(score);
    }

    let first = *query.first()?;
    let is_first_group = |ch: char| {
        if first.is_ascii_lowercase() {
            ch.is_ascii_lowercase()
        } else {
            ch.is_ascii_digit()
        }
    };
    if !is_first_group(first) {
        return None;
    }
    let boundary = query.iter().position(|&ch| !is_first_group(ch))?;
    if !query[boundary..].iter().all(|&ch| {
        if first.is_ascii_lowercase() {
            ch.is_ascii_digit()
        } else {
            ch.is_ascii_lowercase()
        }
    }) {
        return None;
    }
    query.rotate_left(boundary);
    match_query(&name, &query).map(|score| score + SWAPPED_GROUP_PENALTY)
}

fn match_query(name: &[char], query: &[char]) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    if query.len() > name.len() {
        return None;
    }
    let mut characters = name.iter().enumerate();
    let positions = query
        .iter()
        .map(|needle| {
            characters
                .find(|(_, ch)| *ch == needle)
                .map(|(index, _)| index)
        })
        .collect::<Option<Vec<_>>>()?;
    let mut score = score_positions(name, positions);
    // The first valid subsequence can miss a stronger contiguous occurrence.
    for (start, window) in name.windows(query.len()).enumerate() {
        if window == query {
            score = score.min(score_positions(name, start..start + query.len()));
        }
    }
    if name == query {
        score -= EXACT_BONUS;
    }
    Some(score)
}

fn score_positions(name: &[char], positions: impl IntoIterator<Item = usize>) -> i64 {
    let mut score = 0;
    let mut previous = -1;
    let mut consecutive = 0;
    for index in positions {
        let position = index as i64;
        if previous == position - 1 {
            consecutive += 1;
            score -= consecutive * CONSECUTIVE_BONUS;
        } else {
            consecutive = 0;
            if previous >= 0 {
                score += (position - previous - 1) * GAP_PENALTY;
            }
        }
        let at_word_boundary = index == 0 || {
            let preceding = name[index - 1];
            preceding.is_whitespace() || matches!(preceding, '-' | '_' | '.' | '/' | ':')
        };
        if at_word_boundary {
            score -= BOUNDARY_BONUS;
        }
        score += position;
        previous = position;
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_prefers_exact_over_an_earlier_prefix() {
        let values = ["other", "foo/", "foo"];
        assert_eq!(preferred_highlight(values, "foo"), 2);
        assert_eq!(preferred_highlight(values, "fo"), 1);
        assert_eq!(preferred_highlight(values, "FO"), 0);
    }

    #[test]
    fn fuzzy_ranking_prefers_word_boundaries_and_contiguous_matches() {
        assert!(fuzzy_match("x-opus", "opus") < fuzzy_match("xopus", "opus"));
        let contiguous = format!("{}-opus", "x".repeat(17));
        assert_eq!(
            fuzzy_match("openrouter/claude-opus", "opus"),
            fuzzy_match(&contiguous, "opus")
        );
    }

    #[test]
    fn fuzzy_matching_allows_reversed_letter_and_number_groups() {
        assert!(fuzzy_match("claude-4-sonnet", "sonnet4").is_some());
        assert!(fuzzy_match("claude-sonnet-4", "4sonnet").is_some());
        assert!(fuzzy_match("claude-4-sonnet", "sonnet-4").is_none());
    }

    #[test]
    fn argument_ranking_uses_the_strongest_name_or_alias_match() {
        let arguments = [
            CommandArgument {
                value: "development".into(),
                alias: None,
            },
            CommandArgument {
                value: "delivery-env".into(),
                alias: Some("dev".into()),
            },
        ];
        let matches = matching_arguments(&arguments, "dev");
        assert_eq!(matches[0].value, "delivery-env");
    }

    #[test]
    fn skill_commands_prefer_bare_names_and_keep_full_name_search() {
        let skill = SlashCommand {
            name: "skill:memory-md".into(),
            source: SlashCommandSource::Extension,
            ..SlashCommand::builtin("unused", "memory skill")
        };
        let commands = [
            SlashCommand {
                name: "memory-more".into(),
                ..skill.clone()
            },
            skill,
        ];

        assert_eq!(
            matching_commands(&commands, "mem")[0].name,
            "skill:memory-md"
        );
        for query in ["skill:mem", "skilm"] {
            let matches = matching_commands(&commands, query);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].name, "skill:memory-md");
        }
    }
}
