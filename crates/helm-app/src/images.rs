//! Images in the composer: pasted, shown as thumbnails, sent with the
//! message (`docs/specs/M2-session.md` §2.9, 2.4d).

use base64::Engine;
use helm_protocol::core::ImageInput;
use nsh_base::theme;
use nsh_core::element::ImageSrc;
use nsh_core::prelude::*;
use nsh_core::t;

use crate::chat::ChatPane;
use crate::token;

/// Side of a thumbnail.
const THUMB: f32 = 56.0;

/// The id of the next pasted image.
static NEXT_IMAGE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// An image pasted into the composer, with an id given at paste time so
/// its thumbnail row stays its own when others are removed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PendingImage {
    id: u64,
    pub(crate) image: ImageInput,
}

/// What an image shows from: a `data:` URL of a pending image.
fn data_url(image: &ImageInput) -> String {
    format!("data:{};base64,{}", image.mime_type, image.data)
}

impl ChatPane {
    /// Takes the images of a paste into the composer, within the limits;
    /// says what was left out.
    pub(crate) fn paste_images(self, paste: &PasteEvent) {
        let mut skipped = paste.too_large.len();
        self.images.update(|images| {
            for file in &paste.files {
                let fits = ImageInput::TYPES.contains(&file.mime.as_str())
                    && file.data.len() <= ImageInput::MAX_BYTES
                    && images.len() < ImageInput::MAX_COUNT;
                if !fits {
                    skipped += 1;
                    continue;
                }
                images.push(PendingImage {
                    id: NEXT_IMAGE
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                    image: ImageInput {
                        mime_type: file.mime.clone(),
                        data: base64::engine::general_purpose::STANDARD
                            .encode(&file.data),
                    },
                });
            }
        });
        if skipped > 0 {
            tracing::info!("left {} pasted files out of the message", skipped);
            self.notice.set(Some(t!(
                "%{n} 个文件没有加入：只支持 png、jpeg、gif、webp，每张不超过 10 MB，每条最多 10 张",
                n = skipped
            )));
        }
    }

    /// The pending images above the composer, each removable.
    pub(crate) fn image_strip(self) -> impl IntoElement {
        view()
            .px(px(12.0))
            .pt(px(10.0))
            .flex_row()
            .flex_wrap()
            .gap(px(8.0))
            .child(each(
                move || self.images.get(),
                |pending| pending.id,
                move |entry, _| {
                    let pending = entry.get_untracked();
                    let id = pending.id;
                    view()
                        .gap(px(2.0))
                        .items_center()
                        .child(
                            image(ImageSrc::from(data_url(&pending.image)))
                                .w(px(THUMB))
                                .h(px(THUMB))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(move || theme().border)
                                .label(t!("待发送的图片")),
                        )
                        .child(
                            view()
                                .px(px(6.0))
                                .rounded(px(6.0))
                                .hover(|s| s.bg(token("fill")))
                                .label(t!("移除图片"))
                                .on_press(move || {
                                    self.images.update(|images| {
                                        images.retain(|held| held.id != id);
                                    });
                                })
                                .text_color(token("text-3"))
                                .hover(|s| {
                                    s.text_color(move || theme().destructive)
                                })
                                .child(crate::Icon::Close.sized(14.0)),
                        )
                },
            ))
    }

    /// Thumbnails of the files a sent message carried.
    pub(crate) fn sent_images(self, files: Vec<String>) -> impl IntoElement {
        view().flex_row().flex_wrap().gap(px(6.0)).children(
            files.into_iter().map(|file| {
                image(ImageSrc::from(file))
                    .w(px(THUMB * 2.0))
                    .h(px(THUMB * 2.0))
                    .rounded(px(8.0))
                    .label(t!("已发送的图片"))
            }),
        )
    }
}
