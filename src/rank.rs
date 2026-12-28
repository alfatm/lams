//! Merges what the lanes of a search have found into one order.

use std::collections::HashMap;

use uuid::Uuid;

/// One word of the query.
#[derive(Debug, Clone, Default)]
pub struct Term {
    /// Each revision with the word, and how much the word stands out in it, from 0 to 1.
    pub ranks: Vec<(Uuid, f32)>,
    /// How many have it, also beyond the limit of `ranks`.
    pub found: i64,
    /// Found as another spelling.
    pub misspelled: bool,
}

impl Term {
    pub fn new(rows: Vec<(Uuid, f32, i64)>, misspelled: bool) -> Self {
        let found = rows.first().map_or(0, |(_, _, found)| *found);
        Self { ranks: rows.into_iter().map(|(id, rank, _)| (id, rank)).collect(), found, misspelled }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Lanes {
    /// How many revisions were searched.
    pub total: i64,
    pub terms: Vec<Term>,
    /// The cosine likeness of the most similar ones.
    pub meaning: Vec<(Uuid, f32)>,
}

/// The best first, without the tail that is much worse than the best.
#[derive(Debug, Clone, Default)]
pub struct Merged {
    pub best: Vec<Uuid>,
    /// The words of the query hardly occur, so the best may still be unrelated.
    pub weak: bool,
}

// Measured on the tuning half of `tests/search`; the result hardly changes around these values.

/// Every text is somewhat like every other one: likeness counts from here on.
const LIKENESS_FLOOR: f32 = 0.5;
/// A likeness of 0.7 weighs as much as all words of the query standing in the title.
const LIKENESS_WEIGHT: f32 = 5.0;
/// Results below this share of the best score are cut off. It halves the answer and loses nothing.
const TAIL: f32 = 0.5;
const WEAK_BELOW: f32 = 0.4;
/// What PostgreSQL's `ts_rank` gives to one word in the title.
const RANK_IN_TITLE: f32 = 0.607_927;

pub fn merge(lanes: &Lanes, limit: usize) -> Merged {
    let weights: Vec<f32> = lanes.terms.iter().map(|term| rarity(term.found, lanes.total)).collect();
    let all: f32 = weights.iter().sum();
    let mut scores: HashMap<Uuid, f32> = HashMap::new();
    for (term, weight) in lanes.terms.iter().zip(&weights) {
        let whole = if term.misspelled { 1.0 } else { RANK_IN_TITLE };
        for (id, rank) in &term.ranks {
            *scores.entry(*id).or_default() += weight / all * (rank / whole).min(1.0);
        }
    }
    let by_words = scores.values().copied().fold(0.0, f32::max);
    for (id, likeness) in &lanes.meaning {
        if *likeness > LIKENESS_FLOOR {
            *scores.entry(*id).or_default() += LIKENESS_WEIGHT * (likeness - LIKENESS_FLOOR);
        }
    }
    let mut order: Vec<(Uuid, f32)> = scores.into_iter().collect();
    // Of equals the newest first: the ids grow with time.
    order.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.cmp(&a.0)));
    let least = order.first().map_or(0.0, |(_, best)| best * TAIL);
    let best: Vec<Uuid> =
        order.into_iter().take(limit).take_while(|(_, score)| *score >= least).map(|(id, _)| id).collect();
    Merged { weak: !best.is_empty() && by_words < WEAK_BELOW, best }
}

/// The weight of a word as in BM25. One that is nowhere weighs like the rarest: the query asked for it.
fn rarity(found: i64, total: i64) -> f32 {
    let (found, total) = (found.max(1) as f32, total.max(1) as f32);
    (1.0 + (total - found + 0.5) / (found + 0.5)).ln()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Uuid = Uuid::from_u128(1);
    const B: Uuid = Uuid::from_u128(2);
    const C: Uuid = Uuid::from_u128(3);

    fn term(ranks: &[(Uuid, f32)], found: i64) -> Term {
        Term { ranks: ranks.to_vec(), found, misspelled: false }
    }

    #[test]
    fn a_rare_word_outweighs_a_common_one() {
        let terms = vec![term(&[(A, 0.4), (C, 0.4)], 60), term(&[(B, 0.4)], 1)];
        let merged = merge(&Lanes { total: 100, terms, meaning: vec![] }, 8);
        assert_eq!(merged.best, [B]);
    }

    #[test]
    fn meaning_finds_what_the_words_miss_and_says_that_it_is_weak() {
        let terms = vec![term(&[], 0), term(&[(A, 0.06)], 1)];
        let merged = merge(&Lanes { total: 100, terms: terms.clone(), meaning: vec![(B, 0.7), (A, 0.45)] }, 8);
        assert_eq!((merged.best, merged.weak), (vec![B], true));
        let exact = vec![term(&[(A, RANK_IN_TITLE)], 1)];
        let merged = merge(&Lanes { total: 100, terms: exact, meaning: vec![(B, 0.65)] }, 8);
        assert_eq!((merged.best, merged.weak), (vec![A, B], false));
    }

    #[test]
    fn nothing_found_is_an_empty_answer() {
        let merged = merge(&Lanes { total: 0, terms: vec![term(&[], 0)], meaning: vec![] }, 8);
        assert!(merged.best.is_empty() && !merged.weak);
        assert!(merge(&Lanes::default(), 8).best.is_empty());
    }
}
