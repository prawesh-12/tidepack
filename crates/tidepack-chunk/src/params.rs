use thiserror::Error;

pub const SMALL_FILE_MAX: u64 = 1_048_576;
pub const MIN_LEN: u32 = 262_144;
pub const MAX_LEN: u32 = 4_194_304;
pub const LAMBDA_LOG2: u8 = 19;
pub const WINDOW: u16 = 64;

/// The only chunking algorithm a store may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkAlgorithm {
    PhteV1,
}

/// Parameters stored per repository, so a new release cannot silently move cut
/// points in an existing store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkParams {
    pub algorithm: ChunkAlgorithm,
    pub small_file_max: u64,
    pub min_len: u32,
    pub max_len: u32,
    pub lambda_log2: u8,
    pub window: u16,
}

impl Default for ChunkParams {
    fn default() -> Self {
        Self {
            algorithm: ChunkAlgorithm::PhteV1,
            small_file_max: SMALL_FILE_MAX,
            min_len: MIN_LEN,
            max_len: MAX_LEN,
            lambda_log2: LAMBDA_LOG2,
            window: WINDOW,
        }
    }
}

impl ChunkParams {
    pub fn validate(&self) -> Result<(), ParamsError> {
        if self.min_len == 0 || self.min_len >= self.max_len {
            return Err(ParamsError::MinLen);
        }
        // These size buffers elsewhere (chunker capacities), and the
        // values arrive sealed in the repository config: bound them
        // so a crafted config cannot force giant allocations.
        if self.max_len > 64 * 1024 * 1024 || self.small_file_max > 1024 * 1024 * 1024 {
            return Err(ParamsError::TooLarge);
        }
        if !(12..=24).contains(&self.lambda_log2) {
            return Err(ParamsError::Lambda);
        }
        if !(16..=256).contains(&self.window) {
            return Err(ParamsError::Window);
        }
        Ok(())
    }

    pub fn lambda(&self) -> u64 {
        1u64 << self.lambda_log2
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParamsError {
    #[error("min_len must be non-zero and smaller than max_len")]
    MinLen,
    #[error("max_len or small_file_max is unreasonably large")]
    TooLarge,
    #[error("lambda_log2 must be between 12 and 24")]
    Lambda,
    #[error("window must be between 16 and 256 bytes")]
    Window,
}
