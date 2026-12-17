//! Decodes raw fuzz inputs into the cases each target checks.
//!
//! Every target reads a short fixed header and treats the rest as text, so seed files are a
//! header followed by real YAML and libFuzzer mutates both halves.

/// A deterministic generator for cut positions derived from the header.
pub struct SplitMix(u64);

impl SplitMix {
    /// Seeds the generator.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Returns the next 64-bit value.
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// Returns a value below `bound`, or zero for an empty bound.
    pub fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap_or(u64::MAX)).unwrap_or(0)
    }

    /// Cut positions for an input of `len` bytes: none, every byte, or a random partition.
    pub fn cuts(&mut self, len: usize) -> Vec<usize> {
        match self.below(4) {
            0 => Vec::new(),
            1 => (1..len).collect(),
            _ => {
                let count = self.below(17);
                (0..count).map(|_| self.below(len + 1)).collect()
            }
        }
    }
}

fn header<const N: usize>(data: &[u8]) -> ([u8; N], &[u8]) {
    let mut head = [0; N];
    let split = N.min(data.len());
    let (prefix, rest) = data.split_at(split);
    head.get_mut(..split)
        .unwrap_or_default()
        .copy_from_slice(prefix);
    (head, rest)
}

/// The chunk-invariance header: an 8-byte seed for the partitions.
pub const CHUNK_HEADER: usize = 8;

/// One input and the generator for its partitions.
pub struct ChunkCase<'a> {
    /// The YAML bytes.
    pub input: &'a [u8],
    /// The partition generator.
    pub rng: SplitMix,
}

impl<'a> ChunkCase<'a> {
    /// Decodes the header and input.
    #[must_use]
    pub fn decode(data: &'a [u8]) -> Self {
        let (head, input) = header::<CHUNK_HEADER>(data);
        Self {
            input,
            rng: SplitMix::new(u64::from_le_bytes(head)),
        }
    }
}

/// The merge-key header: two lead lengths and fills, the merge point and a partition seed.
pub const MERGE_HEADER: usize = 8;

/// The largest lead comment payload, about two raw windows.
pub const MAX_LEAD: usize = 1100;

/// Two readers that differ only in a leading comment line before the shared text.
pub struct MergeCase {
    /// The first reader's lead line.
    pub lead_a: Vec<u8>,
    /// The second reader's lead line.
    pub lead_b: Vec<u8>,
    /// Text both readers read before their controls are compared.
    pub body: Vec<u8>,
    /// Text both readers read after the merge point.
    pub suffix: Vec<u8>,
    /// Partition of the suffix for the second reader.
    pub cuts: Vec<usize>,
}

/// One comment line of `len` fill characters; the fill decides how its bytes carry into the
/// next 512-byte window.
#[must_use]
pub fn lead(len: usize, fill: u8) -> Vec<u8> {
    let fill = match fill % 4 {
        0 => "a",
        1 => " ",
        2 => "\u{e9}",
        _ => "\u{10000}",
    };
    format!("#{}\n", fill.repeat(len)).into_bytes()
}

impl MergeCase {
    /// Decodes the header, then splits the rest into body and suffix.
    #[must_use]
    pub fn decode(data: &[u8]) -> Self {
        let ([a0, a1, b0, b1, fills, m0, m1, seed], text) = header::<MERGE_HEADER>(data);
        let length = |low, high| usize::from(u16::from_le_bytes([low, high])) % (MAX_LEAD + 1);
        let at = usize::from(u16::from_le_bytes([m0, m1])) % (text.len() + 1);
        let (body, suffix) = text.split_at(at);
        let mut rng = SplitMix::new(u64::from(seed) | (u64::from(fills) << 8));
        Self {
            lead_a: lead(length(a0, a1), fills),
            lead_b: lead(length(b0, b1), fills >> 2),
            body: body.to_vec(),
            suffix: suffix.to_vec(),
            cuts: rng.cuts(suffix.len()),
        }
    }

    /// Encodes a case with ASCII-filled leads and no suffix partition.
    #[must_use]
    pub fn encode(lead_a: u16, lead_b: u16, body: &[u8], suffix: &[u8]) -> Vec<u8> {
        let at = u16::try_from(body.len()).unwrap_or(u16::MAX);
        let mut data = Vec::new();
        data.extend(lead_a.to_le_bytes());
        data.extend(lead_b.to_le_bytes());
        data.push(0);
        data.extend(at.to_le_bytes());
        data.push(0);
        data.extend(body);
        data.extend(suffix);
        data
    }

    /// The first reader's whole input.
    #[must_use]
    pub fn input_a(&self) -> Vec<u8> {
        [self.lead_a.as_slice(), &self.body, &self.suffix].concat()
    }

    /// The second reader's whole input.
    #[must_use]
    pub fn input_b(&self) -> Vec<u8> {
        [self.lead_b.as_slice(), &self.body, &self.suffix].concat()
    }
}

/// The stage header: the indent width.
pub const STAGE_HEADER: usize = 1;

/// The largest indent width the stage target exercises.
pub const MAX_WIDTH: usize = 16;

/// Text for Helm's and Sprig's text stages.
pub struct StageCase {
    /// The `indent`/`nindent` width.
    pub width: usize,
    /// The text, with invalid UTF-8 replaced as Go's string conversion would not.
    pub text: String,
}

impl StageCase {
    /// Decodes the width and text.
    #[must_use]
    pub fn decode(data: &[u8]) -> Self {
        let ([width], text) = header::<STAGE_HEADER>(data);
        Self {
            width: usize::from(width) % (MAX_WIDTH + 1),
            text: String::from_utf8_lossy(text).into_owned(),
        }
    }
}
