//! A synchronous player with no app runtime or audio callback.
use glyph_framework::{Embed, Player, QueueItem, Status};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let mut queue = Vec::new();
    while let Some(arg) = args.next() {
        queue.push(match arg.to_str() {
            Some("--youtube") => Embed::youtube(
                args.next()
                    .ok_or("missing video ID")?
                    .into_string()
                    .map_err(|_| "invalid video ID")?,
            )
            .into(),
            Some("--soundcloud") => Embed::soundcloud(
                args.next()
                    .ok_or("missing track URL")?
                    .into_string()
                    .map_err(|_| "invalid track URL")?,
            )
            .into(),
            _ => QueueItem::File(arg.into()),
        });
    }
    if queue.is_empty() {
        return Err("pass local audio files, --youtube VIDEO_ID or --soundcloud TRACK_URL".into());
    }
    let player = Player::new()?;
    player.set_volume(0.15);
    player.set_crossfade(Duration::from_secs(3));
    player.play_queue(queue);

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
