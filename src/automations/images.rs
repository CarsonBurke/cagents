//! The images in a bot's instructions.
//!
//! A definition names each by its receipt in the image store of the computer
//! that runs the bot, where the person's file was copied as it was attached.
//! It never has a path: whoever wrote a definition could otherwise have any
//! file of that computer read.

use super::{Definition, agent_execution};
use crate::chat::{Attachment, ImageReference, naming_images};

/// As many as a new agent's first message carries.
pub const MAX_IMAGES: usize = agent_execution::MAX_START_ATTACHMENTS;

/// Why a bot that answers permission prompts can't have images: each prompt is
/// put to its agent in a message of cagents' own, which is only text.
pub const ANSWERS_PROMPTS: &str =
    "The instructions of a bot that answers permission prompts can't have images";

/// Why a bot that follows a saved command can't have images: its runs are told
/// what the command says, which is only text.
pub const FOLLOWS_COMMAND: &str =
    "A bot that runs a saved command can't have images in its instructions";

/// What approving a request with images from a version without them says.
pub const UNSEEN_IMAGES: &str = "The instructions have images that this version of cagents can't show. Update cagents to review them.";

impl Definition {
    /// The images its runs are given with its instructions. A saved command
    /// says everything its runs are told, so they have none.
    pub fn images(&self) -> &[ImageReference] {
        match (&self.command, &self.bot.images) {
            (None, Some(images)) => images,
            _ => &[],
        }
    }

    /// Those images as a message carries them. Their paths are for the image
    /// store to fill in, which goes by the receipts alone.
    pub fn attachments(&self) -> Vec<Attachment> {
        self.images()
            .iter()
            .map(|image| Attachment {
                path: format!("{}.{}", image.id, image.extension).into(),
                reference: Some(image.clone()),
            })
            .collect()
    }

    /// Settles its images as this is saved in place of `saved`: a writer that
    /// says nothing of them, such as an older version, leaves them as they
    /// are, unless its bot now follows a saved command. The instructions name
    /// each, as a message names those it carries.
    ///
    /// None at all stays apart from nothing said, so settling it again takes
    /// them away still. [`Self::images_as_kept`] is for what is stored.
    pub fn settle_images(&mut self, saved: Option<&Self>) {
        if self.bot.images.is_none() && self.command.is_none() {
            self.bot.images = saved.and_then(|saved| saved.bot.images.clone());
        }
        if !self.images().is_empty() {
            self.prompt = naming_images(std::mem::take(&mut self.prompt), &self.attachments());
        }
    }

    /// Settles its images as the record of its bot has them, where one without
    /// images says nothing of them, as every record before them does.
    pub fn images_as_kept(&mut self, saved: Option<&Self>) {
        self.settle_images(saved);
        self.bot.images.take_if(|images| images.is_empty());
    }

    pub(super) fn check_images(&self) -> Result<(), String> {
        let images = self.bot.images.as_deref().unwrap_or_default();
        if images.is_empty() {
            return Ok(());
        }
        if self.command.is_some() {
            return Err(FOLLOWS_COMMAND.into());
        }
        if self.has_permission_prompt() {
            return Err(ANSWERS_PROMPTS.into());
        }
        if images.len() > MAX_IMAGES {
            return Err(format!(
                "Instructions can have at most {MAX_IMAGES} images, and these have {}",
                images.len()
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for image in images {
            image.validate()?;
            if !ids.insert(image.id) {
                return Err(format!(
                    "{} is in the instructions more than once",
                    image.label()
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::share::tests::definition;
    use super::*;
    use crate::{automations::When, chat::attachment_assets as assets};

    fn with_images(images: &[&Attachment]) -> Definition {
        let mut definition = definition();
        let of = |image: &&Attachment| image.reference.clone().unwrap();
        definition.bot.images = Some(images.iter().map(of).collect());
        definition
    }

    fn command() -> crate::automations::CommandChoice {
        crate::automations::CommandChoice {
            id: uuid::Uuid::new_v4(),
            name: "Check the page".into(),
            revision: None,
            input: None,
            question: None,
        }
    }

    #[test]
    fn a_writer_that_says_nothing_of_images_leaves_them() {
        assets::with_test_image(|page| {
            let mut saved = with_images(&[&page]);
            saved.settle_images(None);
            let token = page.reference.as_ref().unwrap().token();
            assert!(saved.prompt.ends_with(&token), "{}", saved.prompt);

            // What 0.2.27 sends: the same bot with other words, and no images.
            let mut older = saved.clone();
            older.bot.images = None;
            older.prompt = "Compare the page.".into();
            older.settle_images(Some(&saved));
            assert_eq!(older.bot.images, saved.bot.images);
            assert!(older.prompt.starts_with("Compare the page."));
            assert!(older.prompt.ends_with(&token), "{}", older.prompt);

            let mut removed = saved.clone();
            removed.bot.images = Some(Vec::new());
            // The daemon settles it, and so does the record it is written to.
            removed.settle_images(Some(&saved));
            removed.settle_images(None);
            removed.images_as_kept(Some(&saved));
            assert_eq!(removed.bot.images, None);

            // One that now follows a saved command leaves them behind.
            let mut follows = saved.clone();
            follows.bot.images = None;
            follows.command = Some(command());
            follows.images_as_kept(Some(&saved));
            assert_eq!(follows.bot.images, None);
        });
    }

    #[test]
    fn a_definition_without_images_is_written_as_before_them() {
        let plain = definition();
        let text = serde_json::to_value(&plain).unwrap();
        assert!(text.get("images").is_none());
        let read: Definition = serde_json::from_value(text).unwrap();
        assert_eq!(read.bot, plain.bot);
    }

    #[test]
    fn a_definition_names_images_by_receipt_and_never_by_path() {
        assets::with_test_image(|page| {
            let definition = with_images(&[&page]);
            let text = serde_json::to_string(&definition).unwrap();
            let folder = page.path.parent().unwrap().to_str().unwrap();
            assert!(!text.contains(folder), "{text}");
            let read: Definition = serde_json::from_str(&text).unwrap();
            assert_eq!(read.bot, definition.bot);
            // The store finds the file; what stands here for a path finds none.
            assert_eq!(assets::resolve(&read.attachments()[0]).unwrap(), page);

            let mut forged = serde_json::to_value(&definition).unwrap();
            forged["images"][0]["path"] = "/etc/passwd".into();
            if let Ok(forged) = serde_json::from_value::<Definition>(forged) {
                assert_eq!(assets::resolve(&forged.attachments()[0]).unwrap(), page);
            }
            let mut forged = serde_json::to_value(&definition).unwrap();
            forged["images"][0]["extension"] = "../../../../etc/passwd".into();
            let forged: Definition = serde_json::from_value(forged).unwrap();
            assert!(forged.validate().is_err());
        });
    }

    #[test]
    fn what_cannot_have_images_or_has_too_many_is_refused() {
        assets::with_test_image(|page| {
            assert_eq!(with_images(&[&page]).validate(), Ok(()));
            let mut answers = with_images(&[&page]);
            answers.when = When::PermissionPrompt {
                scope: crate::automations::PromptScope::Project,
            };
            assert_eq!(answers.validate(), Err(ANSWERS_PROMPTS.into()));
            assert!(with_images(&[&page, &page]).validate().is_err());
            let mut follows = with_images(&[&page]);
            follows.command = Some(command());
            assert_eq!(follows.validate(), Err(FOLLOWS_COMMAND.into()));

            let mut many = with_images(&[]);
            many.bot.images = Some(
                (1..=33)
                    .map(|number| ImageReference {
                        id: uuid::Uuid::new_v4(),
                        number,
                        ..page.reference.clone().unwrap()
                    })
                    .collect(),
            );
            let refusal = many.validate().unwrap_err();
            assert_eq!(
                refusal,
                "Instructions can have at most 32 images, and these have 33"
            );
        });
    }

    #[test]
    fn another_image_is_another_thing_to_agree_to() {
        assets::with_test_image(|page| {
            let other = assets::test_image("other");
            let (one, two) = (with_images(&[&page]), with_images(&[&other]));
            assert!(one.same_execution_as(&one.clone()));
            assert!(!one.same_execution_as(&two));
            assert!(!one.same_execution_as(&definition()));
            let folder = crate::automations::DirectoryIdentity {
                device: 1,
                inode: 2,
            };
            assert_ne!(one.what_it_does(&folder), two.what_it_does(&folder));
        });
    }
}
