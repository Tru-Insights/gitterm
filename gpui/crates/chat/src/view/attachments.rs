//! Native macOS codecs prepare images off the UI thread. Rasterizing first
//! strips source metadata, matching Iced's canvas preparation.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use gitterm_core::chat::types::{ImageAttachment, MAX_IMAGES_PER_MESSAGE, validate_images};
use gpui::StyledImage;
use std::{future::Future, path::PathBuf, pin::Pin};

pub(super) enum Source {
    Clipboard(gpui::Image),
    File(PathBuf),
}
pub(super) struct Prepared {
    payload: ImageAttachment,
    preview: Arc<gpui::RenderImage>,
}

/// The owner supplies a ready agent transport before we read or decode an attachment.
pub type ImageUpload = Box<
    dyn FnOnce(ImageRaster) -> Pin<Box<dyn Future<Output = Result<ImageAttachment, String>> + Send>>
        + Send,
>;
pub type ImageConnection = Pin<Box<dyn Future<Output = Result<ImageUpload, String>> + Send>>;
pub struct ImagePreparation(pub fn(&App) -> Result<ImageConnection, String>);
impl gpui::Global for ImagePreparation {}

/// GPUI already decoded the first frame as BGRA. Keep it in place while
/// sending the TGA header and pieces of the frame to the agent.
pub struct ImageRaster {
    pub media_type: &'static str,
    pub header: [u8; 18],
    image: Arc<gpui::RenderImage>,
}

impl ImageRaster {
    pub fn from_decoded(
        media_type: &'static str,
        decoded: Arc<gpui::RenderImage>,
    ) -> Result<Self, String> {
        let size = decoded.size(0);
        let width = u16::try_from(size.width.0).map_err(|_| "Image is too wide to prepare")?;
        let height = u16::try_from(size.height.0).map_err(|_| "Image is too tall to prepare")?;
        if decoded.as_bytes(0).is_none() || width == 0 || height == 0 {
            return Err("Image has no decoded pixels".into());
        }
        let mut header = [0; 18];
        header[2] = 2;
        header[12..14].copy_from_slice(&width.to_le_bytes());
        header[14..16].copy_from_slice(&height.to_le_bytes());
        header[16..18].copy_from_slice(&[32, 0x28]);
        Ok(Self {
            media_type,
            header,
            image: decoded,
        })
    }

    pub fn pixels(&self) -> &[u8] {
        self.image.as_bytes(0).expect("decoded raster has a frame")
    }
}

fn file_format(path: &std::path::Path) -> Option<gpui::ImageFormat> {
    use gpui::ImageFormat::*;
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => Png,
            "jpg" | "jpeg" => Jpeg,
            "gif" => Gif,
            "webp" => Webp,
            "bmp" => Bmp,
            "tif" | "tiff" => Tiff,
            "ico" => Ico,
            "svg" => Svg,
            "pnm" | "ppm" | "pgm" | "pbm" => Pnm,
            _ => return None,
        },
    )
}

pub(super) struct Thumbnail {
    image: Arc<gpui::RenderImage>,
    size: gpui::Size<gpui::Pixels>,
}

fn transcript_thumbnail(
    payload: &ImageAttachment,
    renderer: gpui::SvgRenderer,
) -> Result<Thumbnail, String> {
    validate_images(std::slice::from_ref(payload))?;
    let format = gpui::ImageFormat::from_mime_type(&payload.media_type)
        .ok_or_else(|| "Unsupported sent image type".to_string())?;
    let decoded = decode_payload(payload, format, renderer)?;
    let intrinsic = decoded.size(0);
    let width = intrinsic.width.0 as f32;
    let height = intrinsic.height.0 as f32;
    if width <= 0. || height <= 0. {
        return Err("Sent image has no pixels".into());
    }
    let scale = (160. / width).min(120. / height).min(1.);
    Ok(Thumbnail {
        image: decoded,
        size: size(px(width * scale), px(height * scale)),
    })
}

fn decode_payload(
    payload: &ImageAttachment,
    format: gpui::ImageFormat,
    renderer: gpui::SvgRenderer,
) -> Result<Arc<gpui::RenderImage>, String> {
    let bytes = STANDARD
        .decode(&payload.data)
        .map_err(|error| format!("Decode image base64: {error}"))?;
    gpui::Image::from_bytes(format, bytes)
        .to_image_data(renderer)
        .map_err(|error| format!("Decode image pixels: {error}"))
}

impl RowView {
    pub(super) fn prepare_sent_images(&mut self, cx: &mut Context<Self>) {
        self.preparing_sent_images = None;
        self.sent_images.clear();
        if self.row.images.is_empty() {
            return;
        }
        let images = self.row.images.clone();
        let renderer = cx.svg_renderer().clone();
        self.preparing_sent_images = Some(cx.spawn(async move |this, cx| {
            let thumbnails = cx
                .background_executor()
                .spawn(async move {
                    images
                        .iter()
                        .map(|image| transcript_thumbnail(image, renderer.clone()))
                        .collect()
                })
                .await;
            _ = this.update(cx, |row, cx| {
                row.sent_images = thumbnails;
                row.preparing_sent_images = None;
                row.scroller.update(cx, |state, cx| {
                    state.remeasure_items(row.index..row.index + 1, cx);
                });
                cx.notify();
            });
        }));
    }

    pub(super) fn render_sent_images(&self) -> impl IntoElement {
        let palette = self.appearance.palette();
        div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .items_start()
            .children(self.preparing_sent_images.is_some().then(|| {
                div()
                    .text_color(rgb(palette.muted))
                    .child("Loading attached images…")
            }))
            .children(
                self.sent_images
                    .iter()
                    .enumerate()
                    .map(|(index, thumbnail)| {
                        let selector = format!("sent-image-{}-{index}", self.row.id);
                        let container = div()
                            .id(gpui::SharedString::from(selector.clone()))
                            .debug_selector(move || selector.clone())
                            .role(gpui::Role::Image)
                            .aria_label(format!("Attached image {}", index + 1))
                            .rounded(px(6.))
                            .overflow_hidden();
                        match thumbnail {
                            Ok(thumbnail) => container
                                .child(
                                    gpui::img(thumbnail.image.clone())
                                        .w(thumbnail.size.width)
                                        .h(thumbnail.size.height)
                                        .object_fit(gpui::ObjectFit::Contain)
                                        .border_1()
                                        .border_color(rgb(palette.border))
                                        .rounded(px(6.)),
                                )
                                .into_any_element(),
                            Err(error) => container
                                .text_color(rgb(palette.err))
                                .child(error.clone())
                                .into_any_element(),
                        }
                    }),
            )
    }
}

fn rasterize(source: Source, renderer: gpui::SvgRenderer) -> Result<ImageRaster, String> {
    let image = match source {
        Source::Clipboard(image) => image,
        Source::File(path) => {
            let format =
                file_format(&path).ok_or_else(|| "Only images can be attached.".to_string())?;
            gpui::Image::from_bytes(
                format,
                std::fs::read(&path).map_err(|e| format!("Read {}: {e}", path.display()))?,
            )
        }
    };
    let decoded = image
        .to_image_data(renderer)
        .map_err(|e| format!("Decode attached image: {e}"))?;
    let media_type = match image.format() {
        gpui::ImageFormat::Ico => "image/x-icon",
        format => format.mime_type(),
    };
    ImageRaster::from_decoded(media_type, decoded)
}

fn prepared(payload: ImageAttachment, renderer: gpui::SvgRenderer) -> Result<Prepared, String> {
    validate_images(std::slice::from_ref(&payload))?;
    let format = gpui::ImageFormat::from_mime_type(&payload.media_type)
        .ok_or("Unsupported prepared image type")?;
    let preview = decode_payload(&payload, format, renderer)?;
    Ok(Prepared { payload, preview })
}

impl ChatView {
    pub fn composer_focus_handle(&self, cx: &gpui::App) -> gpui::FocusHandle {
        self.composer.read(cx).focus_handle(cx).clone()
    }
    pub fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.read(cx).focus_handle(cx).focus(window, cx);
    }
    pub(crate) fn render_attachments(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("composer-attachments")
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .children(self.images.iter().enumerate().map(|(index, _)| {
                let preview = self.image_previews.get(index).cloned().flatten();
                div()
                    .id(("attached-image", index))
                    .relative()
                    .size(px(56.))
                    .border_1()
                    .border_color(rgb(self.appearance.palette().strong))
                    .overflow_hidden()
                    .rounded(px(6.))
                    .bg(rgb(self.appearance.palette().alt))
                    .role(gpui::Role::Group)
                    .aria_label(format!("Attached image {}", index + 1))
                    .children(preview.map(|image| {
                        gpui::img(image)
                            .size_full()
                            .object_fit(gpui::ObjectFit::Cover)
                            .rounded(px(6.))
                    }))
                    .child(
                        Button::new(("remove-image", index))
                            .debug_selector(move || format!("remove-image-{index}"))
                            .label("×")
                            .tooltip("Remove image")
                            .accessibility_label("Remove image")
                            .size(px(18.))
                            .p_0()
                            .rounded_full()
                            .bg(gpui::rgba(0x11111bcc))
                            .absolute()
                            .top(px(2.))
                            .right(px(2.))
                            .on_click(cx.listener(move |view, _, window, cx| {
                                view.remove_image(index, window, cx)
                            })),
                    )
            }))
            .children(self.preparing_image.is_some().then(|| {
                div()
                    .id("preparing-image")
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child("Preparing image…")
                    .child(
                        Button::new("remove-pending-image")
                            .label("×")
                            .debug_selector(|| "remove-pending-image".into())
                            .accessibility_label("Remove image being prepared")
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.preparing_image = None;
                                view.composer
                                    .update(cx, |input, cx| input.focus(window, cx));
                                view.prepare_next_image(cx);
                                Self::notify_transcript(cx);
                            })),
                    )
            }))
    }
    pub(crate) fn paste_images(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let sources: Vec<_> = item
            .entries()
            .iter()
            .flat_map(|entry| match entry {
                gpui::ClipboardEntry::Image(image) => vec![Source::Clipboard(image.clone())],
                gpui::ClipboardEntry::ExternalPaths(paths) => paths
                    .0
                    .iter()
                    .filter(|path| file_format(path).is_some())
                    .cloned()
                    .map(Source::File)
                    .collect(),
                _ => vec![],
            })
            .collect();
        if sources.is_empty() {
            return false;
        }
        self.enqueue_images(sources, cx);
        true
    }
    pub(crate) fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let sources: Vec<_> = paths
            .into_iter()
            .filter(|path| file_format(path).is_some())
            .map(Source::File)
            .collect();
        if sources.is_empty() {
            self.set_status_error("Only images can be attached.".into(), cx);
        }
        self.enqueue_images(sources, cx);
    }
    fn enqueue_images(&mut self, sources: Vec<Source>, cx: &mut Context<Self>) {
        if self.read_only_reason.is_some() || self.callback.is_none() {
            return;
        }
        self.image_queue.extend(sources);
        self.prepare_next_image(cx);
    }
    fn prepare_next_image(&mut self, cx: &mut Context<Self>) {
        if self.preparing_image.is_some() {
            return;
        }
        let Some(source) = self.image_queue.pop_front() else {
            return;
        };
        if self.images.len() >= MAX_IMAGES_PER_MESSAGE {
            self.image_queue.clear();
            self.set_status_error(
                "A message can carry at most 4 images; extra images were not attached.".into(),
                cx,
            );
            return;
        }
        let connect = cx
            .try_global::<ImagePreparation>()
            .ok_or_else(|| "Preview needs the GitTerm agent. Start it from GitTerm.".to_owned())
            .and_then(|preparation| (preparation.0)(cx));
        let connect = match connect {
            Ok(connect) => connect,
            Err(reason) => {
                self.image_queue.clear();
                self.set_status_error(reason, cx);
                return;
            }
        };
        let renderer = cx.svg_renderer();
        self.preparing_image = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let upload = connect.await?;
                let decode = renderer.clone();
                let raster = cx
                    .background_executor()
                    .spawn(async move { rasterize(source, decode) })
                    .await?;
                let payload = upload(raster).await?;
                cx.background_executor()
                    .spawn(async move { prepared(payload, renderer) })
                    .await
            }
            .await;
            _ = this.update(cx, |this, cx| {
                this.preparing_image = None;
                if this.read_only_reason.is_none() {
                    match result {
                        Ok(prepared) => {
                            let mut images = this.images.clone();
                            images.push(prepared.payload);
                            match validate_images(&images) {
                                Ok(()) => {
                                    this.images = images;
                                    this.image_previews.push(Some(prepared.preview));
                                }
                                Err(error) => this.set_status_error(error, cx),
                            }
                        }
                        Err(error) => this.set_status_error(error, cx),
                    }
                }
                this.prepare_next_image(cx);
                Self::notify_transcript(cx);
            });
        }));
        Self::notify_transcript(cx);
    }
    pub(crate) fn remove_image(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index < self.images.len() {
            self.images.remove(index);
            self.image_previews.remove(index);
            self.composer
                .update(cx, |input, cx| input.focus(window, cx));
            Self::notify_transcript(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PNG: &[u8] = include_bytes!("../../../../../assets/icon.iconset/icon_32x32.png");

    #[gpui::test]
    fn image_preparation_uses_first_frame_bgra_and_decodes_thumbnails(
        cx: &mut gpui::TestAppContext,
    ) {
        let renderer = cx.update(|cx| cx.svg_renderer());
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, PNG.to_vec());
        let original = image.to_image_data(renderer.clone()).unwrap();
        let raster = rasterize(Source::Clipboard(image), renderer.clone()).unwrap();
        assert_eq!(raster.media_type, "image/png");
        assert_eq!(raster.header[12..18], [32, 0, 32, 0, 32, 0x28]);
        assert_eq!(original.as_bytes(0).unwrap(), raster.pixels());
        let mut payload = ImageAttachment {
            media_type: "image/png".into(),
            data: STANDARD.encode(PNG),
        };
        let thumbnail = transcript_thumbnail(&payload, renderer.clone()).unwrap();
        assert_eq!(thumbnail.size, size(px(32.), px(32.)));
        assert_eq!(thumbnail.image.as_bytes(0), original.as_bytes(0));
        payload.data = "invalid".into();
        assert!(transcript_thumbnail(&payload, renderer.clone()).is_err());
        assert!(rasterize(Source::Clipboard(gpui::Image::empty()), renderer).is_err());
    }
}
