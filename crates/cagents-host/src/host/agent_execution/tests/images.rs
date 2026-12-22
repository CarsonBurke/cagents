//! Agents started with images their prompts name.

use super::*;
use crate::chat::{ImageReference, attachment_assets::stage_validated};
use base64::{Engine as _, engine::general_purpose::STANDARD};

/// A 1x1 PNG.
const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGMQUDD4DwACBAFgjby7cQAAAABJRU5ErkJggg==";

fn start(
    host: &SharedHost,
    request: &Submit,
    images: &[ImageReference],
) -> Result<Accepted, AcceptanceError> {
    let Destination::New(spec) = &request.destination else {
        unreachable!()
    };
    spawn(
        host,
        &Authority::default(),
        Submitting { request, images },
        spec,
        |refresh| {
            refresh
                .run(host)
                .map_err(|error| AcceptanceError::from(error.message))
        },
    )
}

#[test]
fn a_started_agent_is_sent_the_images_its_prompt_names() {
    if isolated("images::a_started_agent_is_sent_the_images_its_prompt_names").is_some() {
        return;
    }
    let (host, mut request, path) = fixture();
    let root = path.parent().unwrap();
    std::fs::write(root.join("capture-user-frames"), "").unwrap();
    let bytes = STANDARD.decode(PIXEL).unwrap();
    let image = stage_validated(&bytes, "error.png", "png", 1024)
        .unwrap()
        .reference
        .unwrap();
    let agents = || {
        registry(&host)
            .unwrap()
            .lock()
            .unwrap()
            .agents(None)
            .unwrap()
            .len()
    };

    // Refused before there is an agent: an image the prompt leaves unnamed,
    // and one this computer doesn't hold.
    let unnamed = start(&host, &request, std::slice::from_ref(&image)).unwrap_err();
    assert!(unnamed.to_string().contains(&image.token()), "{unnamed}");
    request.prompt = format!("What is wrong here? {}", image.token());
    let elsewhere = ImageReference {
        id: uuid::Uuid::from_u128(1),
        ..image.clone()
    };
    let missing = start(&host, &request, &[elsewhere]).unwrap_err();
    assert!(
        missing.to_string().contains("Attach the image again"),
        "{missing}"
    );
    assert_eq!(agents(), 0);

    let accepted = start(&host, &request, std::slice::from_ref(&image)).unwrap();
    let result = settled(&host, accepted.run.id);
    assert_eq!(result.state, State::Succeeded, "{result:?}");
    let frames = std::fs::read_to_string(root.join("user-frames")).unwrap();
    assert!(frames.contains(PIXEL), "{frames}");
    assert!(frames.contains("What is wrong here?"), "{frames}");

    // The same start again is the same agent; one without its image is not.
    let again = start(&host, &request, &[image]).unwrap();
    assert!(!again.created);
    assert_eq!(again.run.id, accepted.run.id);
    let without = start(&host, &request, &[]).unwrap_err();
    assert!(
        without
            .to_string()
            .contains("idempotency key already identifies a different agent request"),
        "{without}"
    );
    assert_eq!(agents(), 1);
}
