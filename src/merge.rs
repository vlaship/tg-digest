//! Joining the topics of the part summaries by number. The model gets a short
//! numbered list and answers only with numbers, the code joins the topics. So the
//! answer is short, also for hundreds of topics, and no topic or link gets lost on
//! the way: the texts and the links are never written again by the model.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::digest::{Answer, Source, Topic};

/// The longest line of one topic in the list, in characters: a headline and the
/// start of the text are enough to know the event.
const MAX_LINE: usize = 400;

/// With less than this for one topic the headlines are cut, and the model would guess.
const MIN_LINE: usize = 60;

/// A bigger group of repeats is taken as a mistake ("all accidents") and ignored: only one
/// text of a group stays, so a wrong big group would lose a lot of news.
const MAX_REPEATS: usize = 20;

/// What the model found in the list. The numbers start from 1.
#[derive(Debug, Clone, Deserialize)]
pub struct MergePlan {
    /// Topics about the same event: one text stays, with the links of all.
    pub repeats: Vec<Vec<usize>>,
    /// Pieces of one list topic ("New versions"): all texts stay.
    pub lists: Vec<Vec<usize>>,
    /// Stories the last digest already had.
    pub old: Vec<usize>,
}

impl Answer for MergePlan {
    const SHAPE: &'static str = r#"{"repeats":[[1,8],[3,5,12]],"lists":[[4,9]],"old":[7]}"#;

    fn schema() -> Value {
        let groups = |description: &str| {
            json!({
                "type": "array",
                "description": description,
                "items": { "type": "array", "items": { "type": "integer" } }
            })
        };
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["repeats", "lists", "old"],
            "properties": {
                "repeats": groups("Groups of topic numbers. All topics of a group are about the same event. Only groups of two or more."),
                "lists": groups("Groups of topic numbers. All topics of a group are pieces of the same list topic. Only groups of two or more."),
                "old": {
                    "type": "array",
                    "description": "Numbers of the topics that the last digest already had, with nothing new.",
                    "items": { "type": "integer" }
                }
            }
        })
    }

    fn items(&self) -> usize {
        self.repeats.len() + self.lists.len() + self.old.len()
    }
}

/// The topics as a numbered list of at most `budget` characters, one line for each.
/// The lines get shorter when there are many topics. `None`: there are too many.
pub fn numbered_list(topics: &[Topic], budget: usize) -> Option<String> {
    // The line break counts too.
    let line = (budget / topics.len().max(1))
        .saturating_sub(1)
        .min(MAX_LINE);
    if line < MIN_LINE {
        return None;
    }
    let mut out = String::new();
    for (index, topic) in topics.iter().enumerate() {
        let text = format!("{}. {} | {}", index + 1, topic.title, topic.summary);
        // One topic is one line: a line break in a title must not look like a new topic.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        out.extend(text.chars().take(line));
        out.push('\n');
    }
    Some(out)
}

/// Join the topics by the plan. A joined topic takes the place of its first one, the
/// order of the others does not change. Wrong numbers are ignored, and a number
/// counts only in the first group that has it.
pub fn apply(topics: Vec<Topic>, plan: &MergePlan) -> Vec<Topic> {
    let count = topics.len();
    let mut old = vec![false; count];
    for number in &plan.old {
        if let Some(flag) = number.checked_sub(1).and_then(|i| old.get_mut(i)) {
            *flag = true;
        }
    }

    // For the first topic of a group: the whole group, and whether it is a list.
    let mut groups: Vec<Option<(Vec<usize>, bool)>> = vec![None; count];
    let mut grouped = vec![false; count];
    let repeats = plan.repeats.iter().map(|group| (group, false));
    let lists = plan.lists.iter().map(|group| (group, true));
    for (numbers, is_list) in repeats.chain(lists) {
        let mut members: Vec<usize> = numbers
            .iter()
            .filter_map(|number| number.checked_sub(1))
            .filter(|index| *index < count && !grouped[*index])
            .collect();
        members.sort_unstable();
        members.dedup();
        if members.len() < 2 {
            continue;
        }
        if !is_list && members.len() > MAX_REPEATS {
            tracing::warn!(
                topics = members.len(),
                "a group of repeats is too big to be one event, not joining it"
            );
            continue;
        }
        for index in &members {
            grouped[*index] = true;
        }
        let first = members[0];
        groups[first] = Some((members, is_list));
    }

    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        if let Some((members, is_list)) = &groups[index] {
            // One new topic in the group is news: then the whole group stays.
            if members.iter().all(|i| old[*i]) {
                continue;
            }
            let members: Vec<&Topic> = members.iter().map(|i| &topics[*i]).collect();
            out.push(join(&members, *is_list));
        } else if !grouped[index] && !old[index] {
            out.push(topics[index].clone());
        }
    }
    out
}

/// One topic from a group. Repeats: the longest text stays, it has the most facts.
/// A list: all texts stay, one under another.
fn join(members: &[&Topic], is_list: bool) -> Topic {
    let mut sources: Vec<Source> = Vec::new();
    for source in members.iter().flat_map(|t| &t.sources) {
        if !sources.iter().any(|s| s.url == source.url) {
            sources.push(source.clone());
        }
    }
    let (title, summary) = if is_list {
        let mut texts: Vec<&str> = Vec::new();
        for topic in members {
            let text = topic.summary.trim();
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
        (members[0].title.clone(), texts.join("\n"))
    } else {
        let mut best = members[0];
        for topic in members {
            if topic.summary.chars().count() > best.summary.chars().count() {
                best = topic;
            }
        }
        (best.title.clone(), best.summary.clone())
    };
    Topic {
        title,
        summary,
        sources,
    }
}
