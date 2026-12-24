//! The chat pane's modules that render without the application, under the
//! paths they have in its `chat_ui`.

pub mod artifacts;
pub mod attachment_draft;
pub mod attachment_tile;
pub mod clipboard_image;
pub mod draft_choice;
pub mod draft_images;
pub mod edit_card;
pub mod find;
pub mod fold;
pub mod hover;
pub mod image_decode;
pub mod image_preview;
pub mod layout;
pub mod markdown;
pub mod markdown_source;
pub mod math;
pub mod monospace;
pub mod patch_view;
pub use cagents_ui_kit::picture_grid;
pub mod prose_document;
pub mod pull_request_links;
pub mod quotes;
pub mod reader_source;
pub mod reasoning;
pub mod retained;
pub mod revised;
pub mod row_owners;
pub mod syntax_fences;
pub use cagents_ui_kit::table_layout;
pub mod text_copy;
pub use cagents::chat::tool_title;
pub mod unloaded;
pub mod virtualized;
