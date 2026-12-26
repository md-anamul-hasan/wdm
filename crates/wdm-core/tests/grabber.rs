use wdm_core::engine::SiteGrabberService;

#[tokio::test]
async fn grab_links_direct_media_url_returns_immediate_item() {
    let results = SiteGrabberService::grab_links("https://example.com/assets/video_clip.mp4", None)
        .await
        .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].file_name, "video_clip.mp4");
    assert_eq!(results[0].category, "Video");
    assert_eq!(results[0].extension, "mp4");
    assert!(results[0].is_selected);
}

#[tokio::test]
async fn grab_links_direct_archive_url_returns_compressed_category() {
    let results =
        SiteGrabberService::grab_links("https://download.server.net/packages/app-v1.0.zip", None)
            .await
            .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].file_name, "app-v1.0.zip");
    assert_eq!(results[0].category, "Compressed");
    assert_eq!(results[0].extension, "zip");
}

#[tokio::test]
async fn grab_links_empty_url_returns_empty_list() {
    let results = SiteGrabberService::grab_links("", None).await.unwrap();

    assert!(results.is_empty());
}

/// A page that never ends is read up to the limit, not until memory runs out.
#[tokio::test]
async fn grab_links_stops_reading_an_endless_page() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page = format!("http://{}/page", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let _ = client.read(&mut [0u8; 4096]).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<a href=\"/a.zip\">a</a>";
        client.write_all(head.as_bytes()).await.unwrap();
        while client.write_all(&[b' '; 64 * 1024]).await.is_ok() {}
    });

    let results = SiteGrabberService::grab_links(&page, None).await.unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].file_name, "a.zip");
}
