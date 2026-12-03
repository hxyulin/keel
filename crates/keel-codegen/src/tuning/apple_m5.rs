// Elapsed time of `add r, r, r, lsl #shift` over `mul`, measured on an Apple M5
// Max in October 2026 with paired runs. These are not scheduling estimates.
// `chain_ratio_upper` is the upper 95% bootstrap bound for one dependency chain,
// `parallel_ratio` the median for eight independent streams. Add a row only from
// a measurement.
use super::Alternative;
pub(super) const MULTIPLY_ALTERNATIVES: &[Alternative] = &[
    Alternative {
        bits: 32,
        constant: 3,
        shift: 1,
        chain_ratio_upper: 0.6974479069557672,
        parallel_ratio: 0.987546250801111,
    },
    Alternative {
        bits: 32,
        constant: 5,
        shift: 2,
        chain_ratio_upper: 0.6819665550913633,
        parallel_ratio: 0.9936410275251656,
    },
    Alternative {
        bits: 32,
        constant: 9,
        shift: 3,
        chain_ratio_upper: 0.6716573509058116,
        parallel_ratio: 0.9843882464968692,
    },
    Alternative {
        bits: 64,
        constant: 3,
        shift: 1,
        chain_ratio_upper: 0.6723465098330152,
        parallel_ratio: 0.9643823639110662,
    },
    Alternative {
        bits: 64,
        constant: 5,
        shift: 2,
        chain_ratio_upper: 0.6695196715907782,
        parallel_ratio: 0.9721598320555127,
    },
    Alternative {
        bits: 64,
        constant: 9,
        shift: 3,
        chain_ratio_upper: 0.6869496328790612,
        parallel_ratio: 0.9744863655599628,
    },
];
