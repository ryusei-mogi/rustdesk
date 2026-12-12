//! Direct, explicitly paired Macs only. Empty frames renew the input route.
//! Capture runs only while the peer reports an active virtual input consumer.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    collections::VecDeque,
    sync::{
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
extern "C" {
    fn remoteMicBegin() -> u64;
    fn remoteMicEnd(route: u64);
    fn remoteMicWanted(route: u64) -> bool;
    fn remoteMicAuthorized() -> bool;
}
fn paired(role: &str, peer: &str) -> bool {
    std::fs::read_to_string(format!("/Library/Application Support/RustDesk/mic-{role}"))
        .is_ok_and(|s| !s.trim().is_empty() && s.trim() == peer.trim_start_matches("::ffff:"))
}
struct Route(u64);
impl Drop for Route {
    fn drop(&mut self) {
        unsafe { remoteMicEnd(self.0) }
    }
}
struct Sink {
    id: i32,
    tx: SyncSender<Vec<u8>>,
    wanted: Arc<std::sync::atomic::AtomicBool>,
}
use std::sync::atomic::{AtomicBool, Ordering};
static SINK: Mutex<Option<Sink>> = Mutex::new(None);
pub fn receive(id: i32, peer: &str, frame: &[u8]) -> Option<bool> {
    if frame.len() > 3840 || frame.len() % 2 != 0 {
        return None;
    }
    let mut guard = SINK.lock().ok()?;
    // The worker holds the second reference until its route has been restored.
    if guard
        .as_ref()
        .is_some_and(|s| Arc::strong_count(&s.wanted) == 1)
    {
        *guard = None;
    }
    if let Some(s) = guard.as_ref() {
        if s.id != id {
            return None;
        }
        match s.tx.try_send(frame.to_vec()) {
            Ok(()) => return frame.is_empty().then(|| s.wanted.load(Ordering::Relaxed)),
            Err(std::sync::mpsc::TrySendError::Full(_)) => return None,
            Err(_) => *guard = None,
        }
    }
    if !frame.is_empty() || !paired("sender", peer) {
        return None;
    }
    let (tx, rx) = sync_channel::<Vec<u8>>(12);
    let wanted = Arc::new(AtomicBool::new(false));
    *guard = Some(Sink {
        id,
        tx,
        wanted: wanted.clone(),
    });
    thread::spawn(move || -> Option<()> {
        let device = cpal::default_host()
            .output_devices()
            .ok()?
            .find(|d| d.name().ok().as_deref() == Some("BlackHole 2ch"))?;
        let config = cpal::StreamConfig {
            channels: 2,
            sample_rate: cpal::SampleRate(48000),
            buffer_size: cpal::BufferSize::Default,
        };
        let ring = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(9600)));
        let read = ring.clone();
        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    data.fill(0.);
                    if let Ok(mut q) = read.try_lock() {
                        for pair in data.chunks_mut(2) {
                            pair.fill(q.pop_front().unwrap_or_default());
                        }
                    }
                },
                |_| {},
                None,
            )
            .ok()?;
        stream.play().ok()?;
        let route = Route(unsafe { remoteMicBegin() });
        if route.0 == 0 {
            return None;
        }
        let mut pulse = Instant::now();
        while pulse.elapsed() < Duration::from_millis(850) {
            let data = rx.recv_timeout(Duration::from_millis(850)).ok()?;
            if data.is_empty() {
                pulse = Instant::now();
                let active = unsafe { remoteMicWanted(route.0) };
                wanted.store(active, Ordering::Relaxed);
                if !active {
                    ring.lock().ok()?.clear();
                }
            } else if wanted.load(Ordering::Relaxed) {
                let mut q = ring.lock().ok()?;
                if q.len() + data.len() / 2 > 9600 {
                    q.clear()
                }
                q.extend(
                    data.chunks_exact(2)
                        .map(|v| i16::from_le_bytes([v[0], v[1]]) as f32 / 32768.),
                );
            }
        }
        None
    });
    Some(false)
}

#[cfg(feature = "flutter")]
mod sender {
    use super::*;
    use crate::{
        client::{Data, Interface},
        flutter::sessions,
        keyboard::client as keyboard,
    };
    use base::message_proto::{Message, Misc};
    static OWNER: Mutex<Option<(String, u64, Option<Instant>)>> = Mutex::new(None);
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    pub fn demand(peer: &str, on: bool) {
        if let Some((name, _, last)) = OWNER.lock().unwrap().as_mut() {
            if name == peer {
                *last = on.then(Instant::now);
            }
        }
    }
    fn capture(tx: SyncSender<Vec<u8>>) -> Option<cpal::Stream> {
        let device = cpal::default_host().default_input_device()?;
        let config: cpal::StreamConfig = device.default_input_config().ok()?.into();
        if config.sample_rate.0 != 48000 || config.channels == 0 {
            return None;
        }
        let channels = config.channels as usize;
        let stream = device
            .build_input_stream(
                &config,
                move |samples: &[f32], _| {
                    for group in samples.chunks(channels * 960) {
                        let data = group
                            .chunks(channels)
                            .flat_map(|v| ((v[0].clamp(-1., 1.) * 32767.) as i16).to_le_bytes())
                            .collect();
                        let _ = tx.try_send(data);
                    }
                },
                |_| {},
                None,
            )
            .ok()?;
        stream.play().ok()?;
        Some(stream)
    }
    pub fn start(id: uuid::Uuid, peer: String) {
        if !paired("target", &peer) {
            return;
        }
        let generation = SEQ.fetch_add(1, Ordering::Relaxed);
        *OWNER.lock().unwrap() = Some((peer, generation, None));
        thread::spawn(move || {
            let mut input = None;
            let (tx, rx) = sync_channel::<Vec<u8>>(8);
            let mut next = Instant::now();
            let mut allowed = false;
            let mut permission_check = Instant::now();
            while keyboard::is_macos_full_remote_mode_active(&id) {
                let Some(session) = sessions::get_session_by_session_id(&id) else {
                    break;
                };
                if !keyboard::macos_session_allows_keyboard(&session) {
                    break;
                }
                let wanted = match OWNER.lock().unwrap().as_ref() {
                    Some((_, n, t)) if *n == generation => {
                        t.is_some_and(|p| p.elapsed() < Duration::from_millis(500))
                    }
                    _ => break,
                };
                let send = |bytes: Vec<u8>| {
                    let mut misc = Misc::new();
                    misc.set_mac_mic_frame(bytes.into());
                    let mut message = Message::new();
                    message.set_misc(misc);
                    session.send(Data::Message(message));
                };
                if Instant::now() >= next {
                    if !allowed && Instant::now() >= permission_check {
                        allowed = unsafe { remoteMicAuthorized() };
                        permission_check = Instant::now() + Duration::from_secs(2);
                    }
                    if allowed {
                        send(vec![]);
                    }
                    next = Instant::now() + Duration::from_millis(100);
                }
                if allowed && wanted {
                    if input.is_none() {
                        input = capture(tx.clone());
                    }
                    if let Ok(data) = rx.recv_timeout(Duration::from_millis(15)) {
                        if keyboard::is_macos_full_remote_mode_active(&id) {
                            send(data);
                        }
                    }
                } else {
                    input = None;
                    while rx.try_recv().is_ok() {}
                    thread::sleep(Duration::from_millis(15));
                }
            }
        });
    }
}
#[cfg(feature = "flutter")]
pub use sender::{demand, start};
