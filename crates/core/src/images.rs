//! Image URLs fetched for providers that take images only inline.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use slopfarm_downstream::Error;
use slopfarm_types::{ChatRequest, Content, ContentPart};
use slopfarm_upstream::Web;
use url::Url;

/// The largest image slopfarm fetches, OpenAI's limit for one image.
const MAX_BYTES: usize = 20 << 20;
/// The most that the images of one request take together.
const MAX_TOTAL: usize = 64 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);

/// Fetches the images of a chat one after another and puts them in it inline.
pub(crate) async fn inline(web: &Web, chat: &mut ChatRequest) -> Result<(), Error> {
    let mut left = MAX_TOTAL;
    for url in remote(chat) {
        *url = (fetch(web, url, &mut left).await).map_err(|reason| {
            Error::bad_request(format!("could not fetch the image {url}: {reason}")).with_code("invalid_image_url")
        })?;
    }
    Ok(())
}

/// The URLs of a chat's images that are not inline.
fn remote(chat: &mut ChatRequest) -> Vec<&mut String> {
    let parts = chat.messages.iter_mut().filter_map(|m| match &mut m.content {
        Some(Content::Parts(parts)) => Some(parts),
        _ => None,
    });
    (parts.flatten())
        .filter_map(|part| match part {
            ContentPart::ImageUrl { image_url, .. } if !image_url.url.starts_with("data:") => Some(&mut image_url.url),
            _ => None,
        })
        .collect()
}

/// The image at an http(s) URL as a data URL. It takes at most `left` bytes, and takes
/// them from `left`.
async fn fetch(web: &Web, url: &str, left: &mut usize) -> Result<String, String> {
    if !Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
        return Err("only http and https URLs can be fetched".into());
    }
    let response = (web.get(url, &[], MAX_BYTES.min(*left), TIMEOUT).await).map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the server answered {status}"));
    }
    let kind = (response.headers().get("content-type"))
        .and_then(|kind| kind.to_str().ok())
        .unwrap_or_default();
    let kind = kind.split(';').next().unwrap_or_default().trim();
    if !kind.starts_with("image/") {
        return Err(format!("the content is {kind:?}, not an image"));
    }
    *left -= response.body().len();
    Ok(format!("data:{kind};base64,{}", STANDARD.encode(response.body())))
}
