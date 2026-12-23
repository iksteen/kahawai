//! Albums read whole, for a client that keeps its own index.
mod common;
use common::*;
use kahawai_core::media::MediaInfo;
use kahawai_mediadb::*;

fn track(album: &str, disc: u32, number: u32) -> MediaInfo {
    MediaInfo {
        duration_ms: Some(u64::from(number) * 1000),
        ..tagged(album, disc, number)
    }
}

fn length(t: &AlbumTrack) -> u64 {
    t.file.media.as_ref().unwrap().duration_ms.unwrap()
}

/// A track that is there twice, as a FLAC and an MP3, plays once and for as
/// long as the one that would be played.
#[tokio::test]
async fn an_albums_length_counts_the_file_that_would_be_played() {
    for lengths in [[100_000, 7_000], [7_000, 100_000]] {
        let (_dir, s) = store().await;
        let (col, _) = s
            .offer_collection("host", &offer("music", MediaType::Music, 3))
            .await
            .unwrap();
        let one = |ms| MediaInfo {
            duration_ms: Some(ms),
            ..tagged("One", 1, 1)
        };
        let files = vec![
            file_media(1, "A/One/01.flac", one(lengths[0])),
            file_media(2, "A/One/01.mp3", one(lengths[1])),
            file_media(3, "A/One/02.flac", track("One", 1, 2)),
        ];
        s.apply_catalogue("host", &delta("music", true, true, 3, files))
            .await
            .unwrap();
        let library = s
            .create_library("Music", MediaType::Music, std::slice::from_ref(&col))
            .await
            .unwrap();
        let page = s.album_page(&library, None, 10).await.unwrap();
        let album = &page.albums[0];
        assert_eq!((page.albums.len(), album.tracks.len()), (1, 2));
        let ids = [album.item.id.as_str()];
        assert_eq!(
            s.album_lengths(&library, &ids).await.unwrap()[&album.item.id],
            album.tracks.iter().map(length).sum::<u64>()
        );
    }
}

#[tokio::test]
async fn album_pages_hold_every_album_once_with_its_tracks_in_order() {
    let (_dir, s) = store().await;
    let (col, _) = s
        .offer_collection("host", &offer("music", MediaType::Music, 6))
        .await
        .unwrap();
    let files = vec![
        file_media(1, "A/One/2-01.flac", track("One", 2, 1)),
        file_media(2, "A/One/1-02.flac", track("One", 1, 2)),
        file_media(3, "A/One/1-01.flac", track("One", 1, 1)),
        file_media(4, "A/Two/01.flac", track("Two", 1, 1)),
        file_media(5, "A/Three/01.flac", track("Three", 1, 1)),
        file_media(6, "A/Three/loose.flac", track("Three", 0, 0)),
    ];
    s.apply_catalogue("host", &delta("music", true, true, 6, files))
        .await
        .unwrap();
    let library = s
        .create_library("Music", MediaType::Music, std::slice::from_ref(&col))
        .await
        .unwrap();

    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = s.album_page(&library, after.as_deref(), 1).await.unwrap();
        assert_eq!(page.albums.len(), 1, "a cursor promises another page");
        seen.extend(page.albums);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert!(
        s.album_page(&library, None, 3)
            .await
            .unwrap()
            .next
            .is_none()
    );
    let mut titles: Vec<_> = seen.iter().map(|a| a.item.title.clone()).collect();
    titles.sort();
    assert_eq!(titles, ["One", "Three", "Two"]);

    let one = seen.iter().find(|a| a.item.title == "One").unwrap();
    let positions: Vec<_> = one.tracks.iter().map(|t| &t.child.position).collect();
    let at = |disc, track| ChildPosition::Track {
        disc: Some(disc),
        track,
    };
    assert_eq!(positions, [&at(1, 1), &at(1, 2), &at(2, 1)]);
    for t in &one.tracks {
        // Each track carries its own file, and the ID playback resolves.
        let played = s.playback_item(&library, &t.child.id).await.unwrap();
        assert_eq!(played.renditions[0].files[0].id, t.file.id);
        assert!(t.file.media.as_ref().unwrap().duration_ms.is_some());
    }
    let three = seen.iter().find(|a| a.item.title == "Three").unwrap();
    assert_eq!(three.tracks.len(), 2, "the unnumbered track is not lost");
    assert!(matches!(
        three.tracks[1].child.position,
        ChildPosition::UnnumberedTrack { .. }
    ));

    let briefs = s.album_briefs(&library).await.unwrap();
    assert_eq!(briefs.len(), 3);
    for album in &seen {
        let brief = briefs.iter().find(|b| b.id == album.item.id).unwrap();
        assert_eq!(brief.tracks, album.tracks.len() as i64);
    }
    let brief = briefs.iter().find(|b| b.id == one.item.id).unwrap();
    assert_eq!((brief.tracks, &brief.newest), (3, &one.item.copy_ids[0]));

    let ids: Vec<&str> = seen.iter().map(|a| a.item.id.as_str()).collect();
    let lengths = s.album_lengths(&library, &ids).await.unwrap();
    for album in &seen {
        let want = album.tracks.iter().map(length).sum::<u64>();
        assert_eq!(lengths[&album.item.id], want, "{}", album.item.title);
    }
    assert_eq!(
        s.album_lengths(&library, &ids[..1]).await.unwrap().len(),
        1,
        "only the ones asked for"
    );

    // Another library's album is not this one's.
    let other = s
        .create_library("Empty", MediaType::Music, &[])
        .await
        .unwrap();
    let empty = s.album_page(&other, None, 10).await.unwrap();
    assert!(empty.albums.is_empty() && empty.next.is_none());
    let hidden = s.album(&other, &one.item.id).await.unwrap_err();
    assert!(hidden.is::<NotFound>());
    assert!(s.album_page(&library, None, 0).await.is_err());
}
