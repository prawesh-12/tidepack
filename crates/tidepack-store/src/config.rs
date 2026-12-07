//! The repository config: workspace name and chunk parameters, sealed as
//! record type 2 so a remote never sees the workspace name.

use serde::{Deserialize, Serialize};
use tidepack_chunk::{ChunkAlgorithm, ChunkParams};

use crate::crypto::{RepoCrypto, open_record, seal_record};
use crate::error::{Result, StoreError};

pub const CONFIG_RECORD_TYPE: u8 = 2;
const CONFIG_CONTEXT: &[u8] = b"config";
const ALGORITHM_PHTE_V1: &str = "phte-v1";

/// Settings fixed at `init` and stored with the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    pub workspace_name: String,
    pub chunk: ChunkParams,
}

#[derive(Serialize, Deserialize)]
struct ConfigBody {
    v: u8,
    workspace_name: String,
    chunk: ChunkBody,
}

#[derive(Serialize, Deserialize)]
struct ChunkBody {
    algorithm: String,
    small_file_max: u64,
    min_len: u32,
    max_len: u32,
    lambda_log2: u8,
    window: u16,
}

impl RepoConfig {
    pub fn seal(&self, crypto: &RepoCrypto) -> Result<Vec<u8>> {
        let ChunkAlgorithm::PhteV1 = self.chunk.algorithm;
        let body = ConfigBody {
            v: crypto.keys.id_key().version() as u8,
            workspace_name: self.workspace_name.clone(),
            chunk: ChunkBody {
                algorithm: ALGORITHM_PHTE_V1.to_owned(),
                small_file_max: self.chunk.small_file_max,
                min_len: self.chunk.min_len,
                max_len: self.chunk.max_len,
                lambda_log2: self.chunk.lambda_log2,
                window: self.chunk.window,
            },
        };
        let json = serde_json::to_vec(&body)
            .map_err(|error| StoreError::corrupt(None, None, format!("config: {error}")))?;
        Ok(seal_record(
            &crypto.keys,
            crypto.repo_id,
            CONFIG_RECORD_TYPE,
            CONFIG_CONTEXT,
            &json,
        )?)
    }

    pub fn open(crypto: &RepoCrypto, sealed: &[u8]) -> Result<Self> {
        let bad =
            |reason: &str| StoreError::corrupt(None, None, format!("repository config {reason}"));
        let json = open_record(
            &crypto.keys,
            crypto.repo_id,
            CONFIG_RECORD_TYPE,
            CONFIG_CONTEXT,
            sealed,
        )
        .map_err(|_| bad("does not open"))?;
        let body: ConfigBody =
            serde_json::from_slice(&json).map_err(|_| bad("is not valid JSON"))?;
        if body.v != crypto.keys.id_key().version() as u8 {
            return Err(bad("version does not match key file"));
        }
        if body.chunk.algorithm != ALGORITHM_PHTE_V1 {
            return Err(bad("has an unknown version or chunking algorithm"));
        }
        let chunk = ChunkParams {
            algorithm: ChunkAlgorithm::PhteV1,
            small_file_max: body.chunk.small_file_max,
            min_len: body.chunk.min_len,
            max_len: body.chunk.max_len,
            lambda_log2: body.chunk.lambda_log2,
            window: body.chunk.window,
        };
        chunk
            .validate()
            .map_err(|_| bad("has invalid chunk parameters"))?;
        Ok(Self {
            workspace_name: body.workspace_name,
            chunk,
        })
    }
}
