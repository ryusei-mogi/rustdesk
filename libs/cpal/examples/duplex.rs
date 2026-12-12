use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{
    sync::{Arc, Mutex},
    thread::sleep,
    time::Duration,
};
fn main() {
    let tmp = std::env::temp_dir().join(format!("rustdesk-test-{}.wav", std::process::id()));
    assert!(std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=930:duration=0.75:sample_rate=48000",
            "-af",
            "volume=0.12"
        ])
        .arg(&tmp)
        .status()
        .unwrap()
        .success());
    let host = cpal::host_from_id(cpal::HostId::ScreenCaptureKit).unwrap();
    let input = host
        .default_input_device()
        .expect("Screen recording unavailable");
    let cfg = input.default_input_config().unwrap().config();
    let output = cpal::default_host()
        .output_devices()
        .unwrap()
        .find(|d| d.name().unwrap() == "BlackHole 2ch")
        .unwrap();
    let mut pos = 0u32;
    let tx = output
        .build_output_stream(
            &cfg,
            move |data: &mut [f32], _| {
                for f in data.chunks_mut(2) {
                    f.fill((pos as f32 * std::f32::consts::TAU / 80.).sin() * 0.02);
                    pos = (pos + 1) % 80;
                }
            },
            |_| {},
            None,
        )
        .unwrap();
    let levels = Arc::new(Mutex::new([0f64; 5]));
    let shared = levels.clone();
    let rx = input
        .build_input_stream(
            &cfg,
            move |data: &[f32], _| {
                let mut a = shared.lock().unwrap();
                for v in data.chunks(2) {
                    let phase = a[0] * std::f64::consts::TAU / 48000.;
                    let x = v[0] as f64;
                    a[1] += x * (phase * 600.).cos();
                    a[2] += x * (phase * 600.).sin();
                    a[3] += x * (phase * 930.).cos();
                    a[4] += x * (phase * 930.).sin();
                    a[0] += 1.;
                }
            },
            |_| {},
            None,
        )
        .unwrap();
    rx.play().unwrap();
    tx.play().unwrap();
    sleep(Duration::from_millis(600));
    assert!(std::process::Command::new("/usr/bin/afplay")
        .arg(&tmp)
        .status()
        .unwrap()
        .success());
    sleep(Duration::from_millis(350));
    std::fs::remove_file(tmp).unwrap();
    let a = *levels.lock().unwrap();
    let own = a[1].hypot(a[2]) / a[0];
    let other = a[3].hypot(a[4]) / a[0];
    println!("frames {} own600 {:.8} external930 {:.8}", a[0], own, other);
    assert!(other > 0.00001 && own < other * 0.05);
}
