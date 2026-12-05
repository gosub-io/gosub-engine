//! The broker's side of image decoding: one throwaway process per image.

use crate::decoder_process::protocol::{FromDecoder, NaturalClaim, ToDecoder, MAX_INTRINSIC_EDGE};
use gosub_interface::media_decoder::{BrokeredDecode, DecodeError, ImageDecoder, NaturalSize, RasterImage};
use std::time::{Duration, Instant};

/// The argv role name the broker re-execs itself with.
pub const DECODER_ROLE: &str = "decoder";

/// How long one image may take, start to finish.
const DECODE_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest decoded image accepted, as raw RGBA.
///
/// 256 MiB is about 8000×8000 - beyond any plausible page image, and far below
/// what a decompression bomb would ask for. The cap is enforced while
/// accumulating, so an over-large claim costs nothing to reject.
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

/// The largest dimension accepted in a header, so an absurd claim is rejected
/// before it is multiplied out.
const MAX_DIMENSION: u32 = 32_768;

/// Decodes each image in its own short-lived, sandboxed process.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessImageDecoder;

impl ImageDecoder for ProcessImageDecoder {
    fn decode(&self, mime: Option<&str>, bytes: &[u8]) -> Result<BrokeredDecode, DecodeError> {
        match ask_child(ToDecoder::Decode {
            mime: mime.map(str::to_string),
            bytes: bytes.to_vec(),
        })? {
            Answer::Raster(image) => Ok(BrokeredDecode::Raster(image)),
            _ => Err(DecodeError::Failed("the decoder answered the wrong question".into())),
        }
    }

    fn dimensions(&self, mime: Option<&str>, bytes: &[u8]) -> Result<(u32, u32), DecodeError> {
        match ask_child(ToDecoder::Dimensions {
            mime: mime.map(str::to_string),
            bytes: bytes.to_vec(),
        })? {
            Answer::Dimensions(width, height) => Ok((width, height)),
            _ => Err(DecodeError::Failed("the decoder answered the wrong question".into())),
        }
    }
}

/// What one decoder process answered.
enum Answer {
    Raster(RasterImage),
    Dimensions(u32, u32),
    Audit(Option<gosub_sandbox::audit::AuditReport>),
}

impl ProcessImageDecoder {
    /// The escape audit, run in a throwaway decoder process under its lockdown.
    pub fn audit(&self) -> Result<Option<gosub_sandbox::audit::AuditReport>, DecodeError> {
        match ask_child(ToDecoder::Audit)? {
            Answer::Audit(report) => Ok(report),
            _ => Err(DecodeError::Failed("the decoder answered the wrong question".into())),
        }
    }
}

fn ask_child(request: ToDecoder) -> Result<Answer, DecodeError> {
    // Same guard as the network process: a child that never dispatched is
    // running embedder startup, and spawning from there would repeat forever.
    if crate::child_process::is_child_process() {
        return Err(DecodeError::Failed(
            "refusing to spawn a decoder from an undispatched child process".into(),
        ));
    }

    let exe = std::env::current_exe().map_err(|e| DecodeError::Failed(e.to_string()))?;
    let (ours, theirs) = gosub_ipc::channel::Channel::pair().map_err(|e| DecodeError::Failed(e.to_string()))?;

    let mut child = gosub_sandbox::spawn::spawn(
        &exe,
        &[crate::child_process::ROLE_FLAG, DECODER_ROLE],
        theirs,
        // Nothing to reach: a decoder has no business on the network, so it goes
        // in an empty namespace as well as being denied the syscalls.
        gosub_sandbox::NamespaceIsolation::Full,
        gosub_sandbox::spawn::ContainerProfile {
            name: "gosub-decoder",
            internet: false,
            fs_grant: None,
            data_limit: None,
            extra_fds: &[],
            max_tasks: 16,
            file_size_limit: None,
        },
    )
    .map_err(|e| DecodeError::Failed(format!("could not spawn a decoder: {e}")))?;

    if let Err(e) = gosub_sandbox::confine_spawned_child(&child) {
        log::warn!("could not apply parent-side confinement to the decoder: {e}");
    }

    let result = exchange(ours, request);

    // Kill before reaping, on every path: a decoder that will not exit - wedged
    // or hostile - must not be able to hold this thread open.
    let _ = child.kill();
    let _ = child.wait();

    result
}

/// A raster on its way in: the header's (checked) claims and the pixels so far.
struct Transfer {
    width: u32,
    height: u32,
    intrinsic: (u32, u32),
    natural: Option<NaturalSize>,
    len: u64,
    buffer: Vec<u8>,
}

/// Send the image and read back what the decoder makes of it.
fn exchange(channel: gosub_ipc::channel::Channel, request: ToDecoder) -> Result<Answer, DecodeError> {
    exchange_within(channel, request, DECODE_TIMEOUT)
}

/// [`exchange`] with the whole exchange bounded by `timeout`.
fn exchange_within(
    channel: gosub_ipc::channel::Channel,
    request: ToDecoder,
    timeout: Duration,
) -> Result<Answer, DecodeError> {
    let mut link = gosub_ipc::Endpoint::from_channel(channel).map_err(|e| DecodeError::Failed(e.to_string()))?;

    let deadline = Instant::now() + timeout;
    // The socket timeouts are what make the deadline real: without them a
    // decoder that simply stops talking would block this thread forever.
    let _ = link.tx.set_write_timeout(Some(timeout));

    link.send(&request)
        .map_err(|e| DecodeError::Failed(format!("could not hand the image to the decoder: {e}")))?;

    let mut pending: Option<Transfer> = None;
    loop {
        // Each read gets only what is left of the deadline: a decoder that
        // drips a message just before it would otherwise buy a whole new
        // timeout for the next read.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(DecodeError::TimedOut);
        }
        let _ = link.rx.set_read_timeout(Some(left));
        let msg = link.recv::<FromDecoder>().map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut {
                DecodeError::TimedOut
            } else {
                DecodeError::Failed(format!("the decoder stopped responding: {e}"))
            }
        })?;

        match msg {
            FromDecoder::Failed(why) => return Err(DecodeError::Unsupported(why)),
            FromDecoder::Audit(report) => return Ok(Answer::Audit(report)),
            FromDecoder::Dimensions { width, height } => {
                if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
                    return Err(DecodeError::Failed(format!(
                        "implausible image dimensions {width}x{height}"
                    )));
                }
                return Ok(Answer::Dimensions(width, height));
            }
            FromDecoder::RasterHeader {
                width,
                height,
                intrinsic_width,
                intrinsic_height,
                natural,
                len,
            } => {
                if pending.is_some() {
                    return Err(DecodeError::Failed("the decoder sent two headers".into()));
                }
                // Bound the claim before it is multiplied out or used to size
                // anything: every value here came from the untrusted side.
                if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
                    return Err(DecodeError::Failed(format!(
                        "implausible image dimensions {width}x{height}"
                    )));
                }
                let expected = u64::from(width) * u64::from(height) * 4;
                if len != expected {
                    return Err(DecodeError::Failed(format!(
                        "the decoder claimed {len} bytes for a {width}x{height} image, expected {expected}"
                    )));
                }
                if len > MAX_DECODED_BYTES {
                    return Err(DecodeError::Failed(format!(
                        "decoded image of {len} bytes is too large"
                    )));
                }
                // The layout size is a claim too; it goes into layout unchecked
                // otherwise.
                let edge_ok = |v: u32| (1..=MAX_INTRINSIC_EDGE).contains(&v);
                if !edge_ok(intrinsic_width) || !edge_ok(intrinsic_height) {
                    return Err(DecodeError::Failed(format!(
                        "implausible intrinsic size {intrinsic_width}x{intrinsic_height}"
                    )));
                }
                let natural = natural
                    .map(natural_size)
                    .transpose()
                    .map_err(|claim| DecodeError::Failed(format!("implausible natural size {claim:?}")))?;
                pending = Some(Transfer {
                    width,
                    height,
                    intrinsic: (intrinsic_width, intrinsic_height),
                    natural,
                    len,
                    buffer: Vec::with_capacity(len as usize),
                });
            }
            FromDecoder::Chunk(chunk) => {
                let Some(Transfer { len, buffer, .. }) = pending.as_mut() else {
                    return Err(DecodeError::Failed("the decoder sent pixels before a header".into()));
                };
                // Checked per chunk, so a flood is cut off at the first byte past
                // the agreed size rather than after it has been buffered.
                if buffer.len() as u64 + chunk.len() as u64 > *len {
                    return Err(DecodeError::Failed(
                        "the decoder sent more pixels than it announced".into(),
                    ));
                }
                buffer.extend_from_slice(&chunk);
            }
            FromDecoder::RasterEnd => {
                let Some(Transfer {
                    width,
                    height,
                    intrinsic,
                    natural,
                    len,
                    buffer,
                }) = pending.take()
                else {
                    return Err(DecodeError::Failed(
                        "the decoder ended a transfer it never started".into(),
                    ));
                };
                if buffer.len() as u64 != len {
                    return Err(DecodeError::Failed(format!(
                        "the decoder sent {} of {len} announced bytes",
                        buffer.len()
                    )));
                }
                return Ok(Answer::Raster(RasterImage {
                    width,
                    height,
                    intrinsic_width: intrinsic.0,
                    intrinsic_height: intrinsic.1,
                    natural,
                    rgba: bytes::Bytes::from(buffer),
                }));
            }
        }
    }
}

/// A natural size claim, checked like the intrinsic size: every value goes into layout.
fn natural_size(claim: NaturalClaim) -> Result<NaturalSize, NaturalClaim> {
    let edge = MAX_INTRINSIC_EDGE as f32;
    let length_ok = |v: Option<f32>| v.is_none_or(|v| v.is_finite() && v > 0.0 && v <= edge);
    let ratio_ok = claim
        .ratio
        .is_none_or(|r| r.is_finite() && (1.0 / edge..=edge).contains(&r));
    if length_ok(claim.width) && length_ok(claim.height) && ratio_ok {
        Ok(NaturalSize {
            width: claim.width,
            height: claim.height,
            ratio: claim.ratio,
        })
    } else {
        Err(claim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decoder that answers late with a valid header and then goes quiet
    /// must not get a fresh timeout for the next read: the exchange as a
    /// whole stays within its bound.
    #[test]
    fn a_late_header_does_not_extend_the_deadline() {
        let (ours, theirs) = gosub_ipc::channel::Channel::pair().expect("channel pair");
        let decoder = std::thread::spawn(move || {
            let mut link = gosub_ipc::Endpoint::from_channel(theirs).expect("endpoint");
            let _ = link.recv::<ToDecoder>();
            std::thread::sleep(Duration::from_millis(300));
            let _ = link.send(&FromDecoder::RasterHeader {
                width: 1,
                height: 1,
                intrinsic_width: 1,
                intrinsic_height: 1,
                natural: None,
                len: 4,
            });
            // Silent, but still connected: a closed link would end the read early.
            std::thread::sleep(Duration::from_millis(1000));
        });

        let started = Instant::now();
        let request = ToDecoder::Decode {
            mime: None,
            bytes: vec![0],
        };
        let result = exchange_within(ours, request, Duration::from_millis(400));
        let took = started.elapsed();

        assert!(matches!(result, Err(DecodeError::TimedOut)), "expected a timeout");
        assert!(
            took < Duration::from_millis(600),
            "the exchange ran {took:?} past a 400ms bound"
        );
        decoder.join().unwrap();
    }

    /// A decoder that answers with a 1x1 raster carrying `natural`.
    fn answer_with(natural: Option<NaturalClaim>) -> Result<Answer, DecodeError> {
        let (ours, theirs) = gosub_ipc::channel::Channel::pair().expect("channel pair");
        let decoder = std::thread::spawn(move || {
            let mut link = gosub_ipc::Endpoint::from_channel(theirs).expect("endpoint");
            let _ = link.recv::<ToDecoder>();
            let _ = link.send(&FromDecoder::RasterHeader {
                width: 1,
                height: 1,
                intrinsic_width: 24,
                intrinsic_height: 24,
                natural,
                len: 4,
            });
            let _ = link.send(&FromDecoder::Chunk(vec![0; 4]));
            let _ = link.send(&FromDecoder::RasterEnd);
        });
        let request = ToDecoder::Decode {
            mime: None,
            bytes: vec![0],
        };
        let answer = exchange_within(ours, request, Duration::from_secs(5));
        decoder.join().unwrap();
        answer
    }

    /// What an SVG left out of its size comes through with the pixels, so the broker does not
    /// take the size the decoder rasterized at for one the SVG gave.
    #[test]
    fn a_natural_size_claim_comes_through() {
        let claim = NaturalClaim {
            width: None,
            height: None,
            ratio: Some(2.0),
        };
        let Ok(Answer::Raster(raster)) = answer_with(Some(claim)) else {
            panic!("no raster");
        };
        let natural = NaturalSize {
            width: None,
            height: None,
            ratio: Some(2.0),
        };
        assert_eq!(raster.natural, Some(natural));
        assert!(matches!(
            answer_with(None),
            Ok(Answer::Raster(RasterImage { natural: None, .. }))
        ));
    }

    /// The claim goes into layout, so it is bounded like the intrinsic size.
    #[test]
    fn an_implausible_natural_size_is_refused() {
        let edge = MAX_INTRINSIC_EDGE as f32;
        let claims = [
            (Some(0.0), None, None),
            (Some(-1.0), None, None),
            (None, Some(edge * 2.0), None),
            (Some(f32::NAN), None, None),
            (None, None, Some(f32::INFINITY)),
            (None, None, Some(0.0)),
            (None, None, Some(edge * 2.0)),
            (None, None, Some(1.0 / (edge * 2.0))),
        ];
        for (width, height, ratio) in claims {
            let claim = NaturalClaim { width, height, ratio };
            assert!(
                matches!(answer_with(Some(claim)), Err(DecodeError::Failed(_))),
                "{claim:?} was accepted"
            );
        }
    }
}
