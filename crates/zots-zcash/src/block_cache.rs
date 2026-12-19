//! Minimal in-memory compact block cache for `zcash_client_backend::sync::run`.
//!
//! Replaces `zcash_client_memory::MemBlockCache`, which is not published on
//! crates.io. Blocks are kept only for the duration of one sync.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;

use async_trait::async_trait;
use zcash_client_backend::data_api::chain::{BlockCache, BlockSource, error};
use zcash_client_backend::data_api::scanning::ScanRange;
use zcash_client_backend::proto::compact_formats::CompactBlock;
use zcash_protocol::consensus::BlockHeight;

/// Error returned by [`MemBlockCache`].
#[derive(Debug)]
pub struct MemBlockCacheError(&'static str);

impl fmt::Display for MemBlockCacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "block cache error: {}", self.0)
    }
}

impl std::error::Error for MemBlockCacheError {}

const POISONED: MemBlockCacheError = MemBlockCacheError("cache lock poisoned");

/// Compact blocks keyed by height.
#[derive(Default)]
pub struct MemBlockCache {
    blocks: Mutex<BTreeMap<u32, CompactBlock>>,
}

impl MemBlockCache {
    pub fn new() -> Self {
        Self::default()
    }
}

fn height_of(block: &CompactBlock) -> u32 {
    // Compact block heights are u64 on the wire but always fit in u32.
    block.height as u32
}

impl BlockSource for MemBlockCache {
    type Error = MemBlockCacheError;

    fn with_blocks<F, WalletErrT>(
        &self,
        from_height: Option<BlockHeight>,
        limit: Option<usize>,
        mut with_block: F,
    ) -> Result<(), error::Error<WalletErrT, Self::Error>>
    where
        F: FnMut(CompactBlock) -> Result<(), error::Error<WalletErrT, Self::Error>>,
    {
        let selected: Vec<CompactBlock> = {
            let blocks = self
                .blocks
                .lock()
                .map_err(|_| error::Error::BlockSource(POISONED))?;
            let start = from_height.map(u32::from).unwrap_or(0);
            blocks
                .range(start..)
                .take(limit.unwrap_or(usize::MAX))
                .map(|(_, block)| block.clone())
                .collect()
        };
        for block in selected {
            with_block(block)?;
        }
        Ok(())
    }
}

#[async_trait]
impl BlockCache for MemBlockCache {
    fn get_tip_height(&self, range: Option<&ScanRange>) -> Result<Option<BlockHeight>, Self::Error> {
        let blocks = self.blocks.lock().map_err(|_| POISONED)?;
        let tip = match range {
            Some(range) => {
                let start = u32::from(range.block_range().start);
                let end = u32::from(range.block_range().end);
                blocks.range(start..end).next_back().map(|(h, _)| *h)
            }
            None => blocks.keys().next_back().copied(),
        };
        Ok(tip.map(BlockHeight::from_u32))
    }

    async fn read(&self, range: &ScanRange) -> Result<Vec<CompactBlock>, Self::Error> {
        let blocks = self.blocks.lock().map_err(|_| POISONED)?;
        let start = u32::from(range.block_range().start);
        let end = u32::from(range.block_range().end);
        // Contiguous blocks from the start of the range (short reads are allowed).
        let mut out = Vec::new();
        let mut expected = start;
        for (height, block) in blocks.range(start..end) {
            if *height != expected {
                break;
            }
            out.push(block.clone());
            expected += 1;
        }
        Ok(out)
    }

    async fn insert(&self, compact_blocks: Vec<CompactBlock>) -> Result<(), Self::Error> {
        let mut blocks = self.blocks.lock().map_err(|_| POISONED)?;
        for block in compact_blocks {
            blocks.insert(height_of(&block), block);
        }
        Ok(())
    }

    async fn delete(&self, range: ScanRange) -> Result<(), Self::Error> {
        let mut blocks = self.blocks.lock().map_err(|_| POISONED)?;
        let start = u32::from(range.block_range().start);
        let end = u32::from(range.block_range().end);
        blocks.retain(|height, _| !(start..end).contains(height));
        Ok(())
    }
}
