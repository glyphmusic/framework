//! Print the lyrics of a song without playing it.
//! cargo run --features online --example lyrics -- "Artist" "Title"
use glyph_framework::{online::LrcLib, Framework, Hit};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(artist), Some(title)) = (args.next(), args.next()) else {
        return Err("pass an artist and a title".into());
    };
    let mut sdk = Framework::default();
    sdk.register_lyrics(LrcLib::new()?);
    let hit = Hit::song(artist, title);
    let lyrics = sdk.lyrics(&hit).await?.ok_or("no lyrics found")?;
    println!("From {} {:?}", lyrics.provider, lyrics.credit);
    if lyrics.synced.is_empty() {
        println!("{}", lyrics.text());
    }
    for line in &lyrics.synced {
        println!("{:>7.2}  {}", line.start.as_secs_f64(), line.text);
    }
    Ok(())
}
