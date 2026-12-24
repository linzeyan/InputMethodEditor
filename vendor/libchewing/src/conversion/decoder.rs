//! Decode WordLattice to ranked hypotheses

use std::{cmp::Ordering, ops::Neg};

use crate::{
    conversion::word_lattice::{Edge, Lattice},
    lm::static_lm::StaticLm,
    model::{Candidate, WordId},
    user::HistoryDict,
};

/// Converts word lattice to possible sentence hypotheses.
///
/// The current algorithm runs with complexity O(L·E·K) where *L* is
/// the length of the sentence, *E* is the number of words in the lattice,
/// *K* is the number of returned results.
#[derive(Clone, Debug)]
pub struct Decoder {
    /// Bigram and unigram language model.
    pub lm: StaticLm,
    /// User history based bigram language model.
    pub hist: HistoryDict,
    /// Bigram to unigram back-off weight.
    ///
    /// [`Decoder::LAMBDA`] can be used as the default.
    ///
    /// Valid lambda should be between 0.1 and 0.9. Values outside of that
    /// range will ruin the decoding accuracy.
    pub lambda: f64,
}

/// A possible sentence output.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Hypothesis {
    /// Candidate word or string in input order.
    pub candidates: Vec<Candidate>,
    /// Cost calculated from probabilities. Lower is better.
    pub cost: f64,
}

impl Decoder {
    /// Default bigram to unigram back-off weight
    pub const LAMBDA: f64 = 0.6;

    /// Decodes the word lattice and returns the n-best hypotheses.
    ///
    /// # Parameters
    ///
    /// - `lattice`: a word lattice
    /// - `n`: decode the n-best hypotheses
    ///
    /// # Returns
    ///
    /// A list of [`Hypothesis`] sorted from most likely to least likely.
    pub fn decoden(&self, mut lattice: Lattice, n: u8) -> Vec<Hypothesis> {
        if lattice.edges.is_empty() {
            return vec![Hypothesis::default()];
        }

        // Preferred words come first among the words of their span, and no
        // further: a phrase still beats the preferred characters in it.
        for es in lattice.edges.iter_mut() {
            let costs = Words::new(es.iter().map(|e| &e.cand)).costs_after(self, &Candidate::None);
            let mut ends: Vec<u8> = es.iter().map(|e| e.end).collect();
            ends.sort_unstable();
            ends.dedup();
            for end in ends {
                let span: Vec<usize> = (0..es.len()).filter(|&i| es[i].end == end).collect();
                let bonus =
                    preferred_bonus(span.iter().map(|&i| (is_preferred(&es[i].cand), costs[i])));
                for i in span {
                    if is_preferred(&es[i].cand) {
                        es[i].bonus = bonus;
                    }
                }
            }
        }

        // Prune
        const KEEP_PER_SPAN: usize = 10;
        for es in lattice.edges.iter_mut() {
            if es.len() <= KEEP_PER_SPAN {
                continue;
            }
            let costs = Words::new(es.iter().map(|e| &e.cand)).costs_after(self, &Candidate::None);
            let mut ranked: Vec<_> = es
                .iter()
                .zip(costs)
                .map(|(e, cost)| (e.end, OrderedF64(cost - e.bonus), e.clone()))
                .collect();
            // group by span end, cheapest-first within each span
            ranked.sort_unstable_by_key(|&(end, cost, _)| (end, cost));

            es.clear();
            for group in ranked.chunk_by(|a, b| a.0 == b.0) {
                es.extend(group.iter().take(KEEP_PER_SPAN).map(|(_, _, e)| e.clone()));
            }
        }

        let words: Vec<Words<'_>> = lattice
            .edges
            .iter()
            .map(|es| Words::new(es.iter().map(|e| &e.cand)))
            .collect();
        let paths = find_k_paths(n, &lattice, |prev, start| {
            words[start].costs_after(self, prev)
        });

        debug_assert!(!paths.is_empty());
        paths
    }
    /// Rank the candidate list using the decoder's cost function.
    ///
    /// # Returns
    ///
    /// Candidates sorted from most likely to least likely.
    pub fn rank(&self, candidates: Vec<Candidate>) -> Vec<Candidate> {
        let costs = Words::new(candidates.iter()).costs_after(self, &Candidate::None);
        let bonus = preferred_bonus(candidates.iter().map(is_preferred).zip(costs.iter().copied()));
        let mut ranked: Vec<_> = candidates
            .iter()
            .zip(costs)
            .map(|(c, cost)| {
                let bonus = if is_preferred(c) { bonus } else { 0.0 };
                (OrderedF64(cost - bonus), c)
            })
            .collect();
        ranked.sort_by_key(|&(cost, _)| cost);
        ranked.into_iter().map(|(_, w)| w.clone()).collect()
    }
    /// The cost of `w2` after `w1`, whose bigram the language model has at
    /// `lm_bigram`.
    fn cost_fun(&self, w1: &Candidate, w2: &Candidate, lm_bigram: f64) -> f64 {
        let (wid1, wid2) = match (w1, w2) {
            (Candidate::Word { wid: a, .. }, Candidate::Word { wid: b, .. }) => (*a, *b),
            (Candidate::Word { wid: b, .. }, _) | (_, Candidate::Word { wid: b, .. }) => {
                (WordId(0), *b)
            }
            _ => return ERROR_FLOOR.neg(),
        };
        let (hist_prob, user_pref, alone) = match w2 {
            Candidate::Word {
                wid: _,
                hist_prob,
                user_pref,
                alone,
                ..
            } => (*hist_prob, *user_pref, *alone),
            _ => (f64::NEG_INFINITY, None, 0),
        };
        // The model's count of a word is of all its readings: `alone` is the
        // share of it the reading typed has. The history learns each reading
        // apart. A bigram is the word after another, which tells its reading
        // (教 after 我 is a word of its own, not the 教 of 教育): it stands as
        // counted. With no word before, what the model has for word 0 in its
        // place tells no more than the unigram does.
        let read_as = MANUAL_BOOST_FACTOR * alone as f64 / 100.0;
        let after_word = matches!(w1, Candidate::Word { .. });
        // Linear interpolation base unigram and history unigram
        let p_uni = log10_sum_exp(
            LOG10_LAMBDA_BASE_UNIGRAM + self.lm.unigram(wid2) + read_as,
            LOG10_LAMBDA_HIST_UNIGRAM + hist_prob,
        );
        let p_bi = log10_sum_exp(
            LOG10_LAMBDA_BASE_BIGRAM
                + lm_bigram
                + if after_word { 0.0 } else { read_as },
            LOG10_LAMBDA_HIST_BIGRAM + self.hist.bigram(wid1, wid2),
        );
        // Linear interpolation unigram and bigram
        let bigram_weight = self.lambda.log10();
        let unigram_weight = (1.0 - self.lambda).log10();
        let mixed = log10_sum_exp(bigram_weight + p_bi, unigram_weight + p_uni);
        let cost = -mixed;
        let manual_gain = user_pref.unwrap_or(0) as f64 / 100.0;
        cost - MANUAL_BOOST_FACTOR * manual_gain
    }
}

/// Words that can stand at one place, to weigh after each word that can come
/// before them. The bigrams of a word are one list, decoded from its start:
/// looking all of these up in one pass costs what looking up one does.
struct Words<'a> {
    cands: Vec<&'a Candidate>,
    /// The place in `cands` of each of `wids`.
    places: Vec<usize>,
    /// The ids of the words, in ascending order.
    wids: Vec<WordId>,
}

impl<'a> Words<'a> {
    fn new(cands: impl Iterator<Item = &'a Candidate>) -> Words<'a> {
        let cands: Vec<_> = cands.collect();
        let mut words: Vec<(WordId, usize)> = cands
            .iter()
            .enumerate()
            .filter_map(|(i, cand)| match cand {
                Candidate::Word { wid, .. } => Some((*wid, i)),
                _ => None,
            })
            .collect();
        words.sort_unstable();
        let (wids, places) = words.into_iter().unzip();
        Words {
            cands,
            places,
            wids,
        }
    }

    /// What each costs after `prev`.
    fn costs_after(&self, decoder: &Decoder, prev: &Candidate) -> Vec<f64> {
        let prev_wid = match prev {
            Candidate::Word { wid, .. } => *wid,
            _ => WordId(0),
        };
        let mut bigrams = vec![f64::NEG_INFINITY; self.cands.len()];
        for (&place, bigram) in self
            .places
            .iter()
            .zip(decoder.lm.bigrams(prev_wid, &self.wids))
        {
            bigrams[place] = bigram;
        }
        self.cands
            .iter()
            .zip(bigrams)
            .map(|(cand, bigram)| match (prev, cand) {
                // A character costs what the word before it does alone.
                (Candidate::Word { wid, .. }, Candidate::None | Candidate::Grapheme(_)) => {
                    decoder.cost_fun(prev, cand, decoder.lm.bigram(WordId(0), *wid))
                }
                _ => decoder.cost_fun(prev, cand, bigram),
            })
            .collect()
    }
}

/// How far the best preferred word comes before the best of the rest.
const PREFERRED_MARGIN: f64 = 0.1;

fn is_preferred(cand: &Candidate) -> bool {
    matches!(
        cand,
        Candidate::Word {
            preferred: true,
            ..
        }
    )
}

/// What preferred words need off their cost, all the same, for the best of
/// them to come before the others while keeping their order.
fn preferred_bonus(costs: impl Iterator<Item = (bool, f64)>) -> f64 {
    let (mut preferred, mut others) = (f64::INFINITY, f64::INFINITY);
    for (is_preferred, cost) in costs {
        if is_preferred {
            preferred = preferred.min(cost);
        } else {
            others = others.min(cost);
        }
    }
    if preferred.is_finite() && others.is_finite() {
        (preferred - others + PREFERRED_MARGIN).max(0.0)
    } else {
        0.0
    }
}

const ERROR_FLOOR: f64 = -30.0;
const MANUAL_BOOST_FACTOR: f64 = 5.0;
const LOG10_LAMBDA_HIST_UNIGRAM: f64 = -0.221849;
const LOG10_LAMBDA_BASE_UNIGRAM: f64 = -0.30103;
const LOG10_LAMBDA_HIST_BIGRAM: f64 = -0.221849;
const LOG10_LAMBDA_BASE_BIGRAM: f64 = -0.30103;

#[inline]
fn log10_sum_exp(a: f64, b: f64) -> f64 {
    let hi = a.max(b);
    let lo = a.min(b);
    hi + (1.0 + 10f64.powf(lo - hi)).log10()
}

#[derive(Debug, Clone, Copy)]
struct KEntry {
    cost: f64,
    tid: usize,
}

/// k-best Viterbi over the state space `(position, last surface)`.
///
/// R. Schwartz and Y. . -L. Chow, "The N-best algorithms: an efficient
/// and exact procedure for finding the N most likely sentence
/// hypotheses," International Conference on Acoustics, Speech, and
/// Signal Processing, Albuquerque, NM, USA, 1990, pp. 81-84 vol.1, doi:
/// 10.1109/ICASSP.1990.115542. keywords: {Natural languages;Acoustic
/// beams;Speech},
///
/// `costs_after` gives what each edge from a position costs after a candidate.
fn find_k_paths<F>(k: u8, lattice: &Lattice, costs_after: F) -> Vec<Hypothesis>
where
    F: Fn(&Candidate, usize) -> Vec<f64>,
{
    let len = lattice.len;
    let keep = k as usize;

    let mut trails: Vec<(usize, Edge)> = vec![];
    // layers[p]: up to k-best (cost, tid) prefixes ending at p with a surface.
    let mut layers: Vec<Vec<(Candidate, Vec<KEntry>)>> = vec![vec![]; len + 1];

    trails.push((0, Edge::default()));
    layers[0].push((Candidate::None, vec![KEntry { cost: 0.0, tid: 0 }]));

    for p in 0..len {
        let layer = std::mem::take(&mut layers[p]);
        for (prev, entries) in layer {
            for (e, cost) in lattice.edges[p].iter().zip(costs_after(&prev, p)) {
                let cost = cost - e.bonus;
                let keep_list = get_keep_list(&mut layers[e.end as usize], &e.cand);
                for ent in &entries {
                    insert_keep_k(keep_list, ent.cost + cost, ent.tid, e, &mut trails, keep);
                }
            }
        }
    }

    let mut finals: Vec<KEntry> = layers[len]
        .iter()
        .flat_map(|(_, es)| es.iter().copied())
        .collect();
    finals.sort_by_key(|e| OrderedF64(e.cost));
    finals
        .into_iter()
        .take(keep)
        .map(|e| Hypothesis {
            candidates: reconstruct(&trails, e.tid),
            cost: e.cost,
        })
        .collect()
}

fn get_keep_list<'a>(
    layer: &'a mut Vec<(Candidate, Vec<KEntry>)>,
    surface: &Candidate,
) -> &'a mut Vec<KEntry> {
    if let Some(i) = layer.iter().position(|(s, _)| s == surface) {
        &mut layer[i].1
    } else {
        layer.push((surface.clone(), vec![]));
        let last = layer.len() - 1;
        &mut layer[last].1
    }
}

fn insert_keep_k(
    keep_list: &mut Vec<KEntry>,
    cost: f64,
    parent_tid: usize,
    e: &Edge,
    trails: &mut Vec<(usize, Edge)>,
    keep: usize,
) {
    if keep == 0 {
        return;
    }
    if keep_list.len() == keep && keep_list[keep - 1].cost <= cost {
        return;
    }
    let pos = keep_list.partition_point(|x| x.cost < cost);
    if pos == keep {
        return;
    }
    let tid = trails.len();
    trails.push((parent_tid, e.clone()));
    keep_list.insert(pos, KEntry { cost, tid });
    keep_list.truncate(keep);
}

fn reconstruct(trails: &[(usize, Edge)], tid: usize) -> Vec<Candidate> {
    let mut index = tid;
    let mut acc = vec![];
    while let Some((tid, edge)) = trails.get(index) {
        acc.push(edge.cand.clone());
        index = *tid;
        if index == 0 {
            break;
        }
    }
    acc.reverse();
    acc
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct OrderedF64(f64);

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        // total_cmp is a total order over every f64 bit pattern (incl. ±inf, NaN),
        // so Eq/Ord invariants hold and the heap can never panic on comparison.
        self.0.total_cmp(&other.0)
    }
}

#[cfg(test)]
mod test {
    use crate::{
        conversion::{Hypothesis, Lattice, decoder::find_k_paths, word_lattice::Edge},
        model::{Candidate, WordId},
    };

    fn costs_after(
        lattice: &Lattice,
        cost: fn(&Candidate, &Candidate) -> f64,
    ) -> impl Fn(&Candidate, usize) -> Vec<f64> {
        move |prev, start| {
            let edges = &lattice.edges[start];
            edges.iter().map(|e| cost(prev, &e.cand)).collect()
        }
    }

    fn word(wid: u32) -> Candidate {
        Candidate::Word {
            wid: WordId(wid),
            hist_prob: 0.0,
            user_pref: None,
            preferred: false,
            alone: 0,
        }
    }

    fn simple_cost(_c1: &Candidate, _c2: &Candidate) -> f64 {
        1.0
    }

    #[test]
    fn simple_shortest_path() {
        let lattice = Lattice {
            len: 2,
            edges: vec![
                vec![
                    Edge {
                        end: 1,
                        cand: word(1),
                        bonus: 0.0,
                    },
                    Edge {
                        end: 2,
                        cand: word(3),
                        bonus: 0.0,
                    },
                ],
                vec![Edge {
                    end: 2,
                    cand: word(2),
                    bonus: 0.0,
                }],
            ],
        };

        assert_eq!(
            vec![Hypothesis {
                candidates: vec![word(3),],
                cost: 1.0
            }],
            find_k_paths(1, &lattice, costs_after(&lattice, simple_cost))
        );
    }

    fn multiple_cost(_c1: &Candidate, c2: &Candidate) -> f64 {
        match c2 {
            Candidate::Word { wid, .. } => wid.0 as f64,
            _ => f64::INFINITY,
        }
    }

    #[test]
    fn multi_edge_shortest_path() {
        let lattice = Lattice {
            len: 2,
            edges: vec![
                vec![
                    Edge {
                        end: 1,
                        cand: word(1),
                        bonus: 0.0,
                    },
                    Edge {
                        end: 1,
                        cand: word(4),
                        bonus: 0.0,
                    },
                    Edge {
                        end: 2,
                        cand: word(5),
                        bonus: 0.0,
                    },
                ],
                vec![Edge {
                    end: 2,
                    cand: word(2),
                    bonus: 0.0,
                }],
            ],
        };

        assert_eq!(
            vec![Hypothesis {
                candidates: vec![word(1), word(2),],
                cost: 3.0
            }],
            find_k_paths(1, &lattice, costs_after(&lattice, multiple_cost))
        );
    }

    #[test]
    fn decode_empty_lattice() {
        let lattice = Lattice {
            len: 0,
            edges: vec![],
        };

        assert_eq!(
            vec![Hypothesis {
                candidates: vec![Candidate::None,],
                cost: 0.0
            }],
            find_k_paths(1, &lattice, |_, _| vec![])
        );
    }
}
