//! Windows' own quick packer, the one that it also uses for memory which nobody has needed for a while.

use std::io::{Error, Result};

use windows_sys::Win32::Storage::Compression::*;

/// Packs and unpacks. Each thread needs its own.
pub struct Packer {
    packer: COMPRESSOR_HANDLE,
    unpacker: DECOMPRESSOR_HANDLE,
}

/// Quick rather than small, and without a header: whoever unpacks has to know how much there was.
const WAY: u32 = COMPRESS_ALGORITHM_XPRESS | COMPRESS_RAW;

impl Packer {
    pub fn new() -> Result<Self> {
        let mut both = Self { packer: Default::default(), unpacker: Default::default() };
        // SAFETY: both receive a handle, which is closed when `both` is dropped.
        let made = unsafe {
            CreateCompressor(WAY, std::ptr::null(), &mut both.packer) != 0
                && CreateDecompressor(WAY, std::ptr::null(), &mut both.unpacker) != 0
        };
        if made { Ok(both) } else { Err(Error::last_os_error()) }
    }

    /// Packs `data` and says how large it is now. None if it does not fit into `packed`.
    pub fn pack(&mut self, data: &[u8], packed: &mut [u8]) -> Option<usize> {
        let mut size = 0;
        // SAFETY: both buffers are passed with their real sizes.
        let done = unsafe {
            Compress(self.packer, data.as_ptr().cast(), data.len(), packed.as_mut_ptr().cast(), packed.len(), &mut size)
        };
        (done != 0).then_some(size)
    }

    /// Fills `data` with what was packed.
    pub fn unpack(&mut self, packed: &[u8], data: &mut [u8]) -> Result<()> {
        // SAFETY: as above.
        let done = unsafe {
            let (from, to) = (packed.as_ptr().cast(), data.as_mut_ptr().cast());
            Decompress(self.unpacker, from, packed.len(), to, data.len(), std::ptr::null_mut())
        };
        if done != 0 { Ok(()) } else { Err(Error::last_os_error()) }
    }
}

impl Drop for Packer {
    fn drop(&mut self) {
        // SAFETY: nobody else has them. One that was never made is null, and Windows refuses that.
        unsafe {
            CloseCompressor(self.packer);
            CloseDecompressor(self.unpacker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_comes_back_as_it_was() {
        let mut packer = Packer::new().unwrap();
        let words: Vec<u8> = (0..20_000u32).flat_map(|number| (number / 7).to_le_bytes()).collect();
        let mut packed = vec![0; words.len()];
        for data in [&words[..], &words[..4096], &[0; 65536]] {
            let size = packer.pack(data, &mut packed).unwrap();
            assert!(size < data.len() * 3 / 4, "{size} of {}", data.len());
            let mut again = vec![1; data.len()];
            packer.unpack(&packed[..size], &mut again).unwrap();
            assert!(again == data);
            assert!(packer.unpack(&packed[..size / 2], &mut again).is_err(), "half of it is missing");
        }
        // Noise only gets larger.
        let mut state = 1u64;
        let noise = std::iter::repeat_with(|| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 56) as u8
        });
        let noise: Vec<u8> = noise.take(65536).collect();
        assert_eq!(packer.pack(&noise, &mut packed[..65535]), None);
    }
}
