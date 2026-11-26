//! Binary packing contract used by the legacy protocol adapter.

#[derive(Debug, thiserror::Error)]
pub enum PackerError {
    #[error("failed to compress protocol message")]
    Compression,
    #[error("unpacked protocol message exceeds the byte limit")]
    TooLarge,
    #[error("packed protocol message is malformed")]
    Malformed,
}

pub trait PackerPort: Send + Sync {
    fn pack(&self, message: &[u8]) -> Result<Vec<u8>, PackerError>;
    fn unpack(&self, packed_message: &[u8]) -> Result<Vec<u8>, PackerError> {
        self.unpack_limited(packed_message, usize::MAX)
    }
    fn unpack_limited(
        &self,
        packed_message: &[u8],
        max_bytes: usize,
    ) -> Result<Vec<u8>, PackerError>;
    fn is_packed(&self, message: &[u8]) -> bool;
}
