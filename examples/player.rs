//! A synchronous player with no app runtime or audio callback.
use glyph_framework::{Player, QueueItem, Status};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let files: Vec<_> = std::env::args_os()
        .skip(1)
        .map(|p| QueueItem::File(p.into()))
        .collect();
    if files.is_empty() {
        return Err("pass one or more local audio files".into());
    }
    let player = Player::new()?;
    player.set_volume(0.15);
    player.play_queue(files);

    // In a GUI this would be a render callback. Playback runs independently.
    let mut previous = None;
    loop {
        let state = player.state();
        if let Some(error) = state.error {
            return Err(error.into());
        }
        if state.index != previous {
            if let Some(track) = state.current() {
                println!("Playing {}", track.title());
            }
            previous = state.index;
        }
        if state.status == Status::Ended {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
