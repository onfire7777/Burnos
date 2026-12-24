use crate::Result;
use std::{
    thread::sleep,
    time::{Duration, Instant},
};

/// Keep the bytes alive through the entire playback and stop check.
#[cfg(target_os = "macos")]
pub fn play(
    bytes: &[u8],
    length: Duration,
    mut progress: impl FnMut(Duration) -> bool,
) -> Result<()> {
    use objc2::{
        class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::AnyObject,
    };
    use objc2_foundation::NSData;
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}
    autoreleasepool(|_| {
        let data = NSData::with_bytes(bytes);
        // SAFETY: NSSound copies/retains the NSData. Only this worker touches
        // the sound. The pool lives through playback and the final stop.
        unsafe {
            let sound: objc2::rc::Allocated<AnyObject> = msg_send![class!(NSSound), alloc];
            let sound: Option<Retained<AnyObject>> = msg_send![sound,initWithData:&*data];
            let sound = sound.ok_or("Invalid speech audio")?;
            if !progress(Duration::ZERO) {
                return Ok(());
            }
            let started: bool = msg_send![&*sound, play];
            if !started {
                return Err("Audio output unavailable".into());
            }
            let clock = Instant::now();
            loop {
                sleep(Duration::from_millis(10));
                let playing: bool = msg_send![&*sound, isPlaying];
                if !playing {
                    break;
                }
                if !progress(clock.elapsed()) || clock.elapsed() > length + Duration::from_secs(2) {
                    let _: bool = msg_send![&*sound, stop];
                    break;
                }
            }
        }
        Ok(())
    })
}
#[cfg(windows)]
pub fn play(
    bytes: &[u8],
    length: Duration,
    mut progress: impl FnMut(Duration) -> bool,
) -> Result<()> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    // Aligned backing storage for the WAV header. The async API borrows it
    // until the matching stop call on the same playback thread.
    let mut wav = vec![0u32; bytes.len().div_ceil(4)];
    // SAFETY: allocated len * 4 bytes, independent of source and live through stop.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), wav.as_mut_ptr().cast(), bytes.len()) }
    if !progress(Duration::ZERO) {
        return Ok(());
    }
    // SAFETY: a valid PCM WAVE is passed as an in-memory buffer, never a path.
    if unsafe {
        PlaySoundW(
            wav.as_ptr().cast(),
            null_mut(),
            SND_ASYNC | SND_MEMORY | SND_NODEFAULT,
        )
    } == 0
    {
        return Err("Audio output unavailable".into());
    }
    let clock = Instant::now();
    while clock.elapsed() < length + Duration::from_millis(120) && progress(clock.elapsed()) {
        sleep(Duration::from_millis(10));
    }
    // SAFETY: null sound stops this process's previous async playback.
    unsafe { PlaySoundW(std::ptr::null(), null_mut(), 0) };
    Ok(())
}
#[cfg(not(any(target_os = "macos", windows)))]
pub fn play(_: &[u8], _: Duration, _: impl FnMut(Duration) -> bool) -> Result<()> {
    Err("Unsupported output".into())
}
