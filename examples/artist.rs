//! Show an artist with songs, albums and covers. No async runtime needed.
//! cargo run --features app --example artist -- "Artist" [language]
use glyph_framework::{image_url, ImageSize, Player};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let name = args.next().ok_or("pass an artist")?;
    let language = args.next().unwrap_or_else(|| "en".into());
    let player = Player::builder().online().language(language).build()?;

    // A GUI would keep the lookup and call `get()` on each render.
    let lookup = player.artist(name);
    let Some(page) = lookup.wait().clone()? else {
        return Err("no artist with this name".into());
    };
    println!("{} ({:?} fans)", page.artist.name, page.artist.fans);
    println!("Image {:?}", page.artist.image_url);
    if let Some(biography) = &page.biography {
        println!("{}\n{}", biography.text, biography.url);
    }
    for song in page.top_songs.iter().take(5) {
        println!("Song  {} ({:?})", song.title, song.album);
    }
    for album in page.albums.iter().take(5) {
        println!(
            "Album {} {:?} {:?}",
            album.title, album.release_date, album.kind
        );
    }
    let related: Vec<_> = page.related.iter().map(|a| a.name.as_str()).collect();
    println!("Related {}", related.join(", "));

    if let Some(album) = page.albums.first() {
        let songs = player.album_songs(album).wait().clone()?;
        println!("{} has {} songs", album.title, songs.len());
        // player.play_queue(songs) would play the album.
    }
    if let Some(song) = page.top_songs.first() {
        for cover in player.find_covers(song).wait().clone()? {
            let small = image_url(&cover.url, ImageSize::Small);
            println!("Cover {} {:?} {small}", cover.provider, cover.album);
        }
    }
    Ok(())
}
