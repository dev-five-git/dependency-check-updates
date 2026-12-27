//! Event-based scanner for YAML `image:` keys.
//!
//! Compose services and GitHub Actions job containers spell a container image
//! exactly the same way:
//!
//! ```yaml
//! services:
//!   db:
//!     image: postgres:16-alpine   # Compose
//! jobs:
//!   test:
//!     container:
//!       image: node:20-alpine     # workflow job container
//!     services:
//!       redis:
//!         image: redis:7-alpine   # workflow service container
//! ```
//!
//! One scanner therefore serves both, and the GitHub Actions crate calls into
//! it rather than growing a second copy.
//!
//! Compose services that only `build:` locally still carry an `image:` naming
//! the built artefact. Those names are scanned like any other, and the
//! registry lookup for a purely local name simply fails — the failure is
//! reported per-dependency and nothing is written, so the manifest is never
//! corrupted by a name the registry has never heard of.

use saphyr_parser::{Event, Parser, ScalarStyle};

use crate::image::{ImageLocation, locate};

#[derive(Clone, Copy)]
enum Scope {
    Root,
    Jobs,
    Job,
    Runs,
    Steps,
    Step,
    Services,
    Container,
    Action,
    Image,
    Skip,
}

impl Scope {
    fn child(self, key: &str) -> Self {
        match (self, key) {
            (Self::Root, "jobs") => Self::Jobs,
            (Self::Root, "runs") => Self::Runs,
            (Self::Jobs, _) => Self::Job,
            (Self::Root | Self::Job | Self::Runs, "steps") => Self::Steps,
            (Self::Root | Self::Job, "services") => Self::Services,
            (Self::Services, _) | (Self::Job, "container") => Self::Container,
            // Root mappings and sequences support standalone fragments, too.
            (Self::Root | Self::Job | Self::Step, "uses") => Self::Action,
            (Self::Root | Self::Container, "image") => Self::Image,
            _ => Self::Skip,
        }
    }
}

enum Frame {
    Mapping(Scope, Option<Scope>),
    Sequence(Scope),
}

/// Literal action and image references found in a single YAML event stream.
/// Offsets address original UTF-8 bytes. Aliases are never expanded.
#[derive(Default)]
pub struct YamlPins<'a> {
    /// Literal action references and the byte offset of their first character.
    pub actions: Vec<(&'a str, usize)>,
    images: Vec<ImageLocation>,
}

impl<'a> YamlPins<'a> {
    /// Scan only known YAML paths. A parser error invalidates the entire scan.
    ///
    /// # Errors
    /// Returns the YAML error if the input is not well formed.
    pub fn parse(text: &'a str) -> Result<Self, String> {
        let mut pins = Self::default();
        let mut stack = Vec::new();
        // Markers count characters, whereas our patches address bytes.
        // Advance the cursor only for relevant scalars, in document order.
        let (mut chars, mut bytes) = (0usize, 0usize);
        for event in Parser::new_from_str(text) {
            let (event, span) = event.map_err(|err| err.to_string())?;
            match event {
                Event::MappingEnd | Event::SequenceEnd => {
                    stack.pop();
                    continue;
                }
                Event::MappingStart(..)
                | Event::SequenceStart(..)
                | Event::Scalar(..)
                | Event::Alias(_) => {}
                _ => continue,
            }
            let scope = match stack.last_mut() {
                Some(Frame::Mapping(parent, pending)) => pending.take().unwrap_or_else(|| {
                    *pending = Some(match &event {
                        Event::Scalar(key, ..) => parent.child(key),
                        _ => Scope::Skip,
                    });
                    Scope::Skip
                }),
                Some(Frame::Sequence(item)) => *item,
                None => Scope::Root,
            };
            match event {
                Event::MappingStart(..) => stack.push(Frame::Mapping(scope, None)),
                Event::SequenceStart(..) => stack.push(Frame::Sequence(match scope {
                    Scope::Steps => Scope::Step,
                    Scope::Root => Scope::Root,
                    _ => Scope::Skip,
                })),
                Event::Scalar(value, style, 0, None)
                    if matches!(scope, Scope::Action | Scope::Image | Scope::Container)
                        && !matches!(style, ScalarStyle::Folded | ScalarStyle::Literal) =>
                {
                    let index = span.start.index();
                    let remaining = &text[bytes..];
                    bytes += remaining
                        .char_indices()
                        .nth(index.saturating_sub(chars))
                        .map_or(remaining.len(), |(advance, _)| advance);
                    chars = index;
                    let start = bytes + usize::from(style != ScalarStyle::Plain);
                    // Do not guess a byte range for escaped or multiline values.
                    let Some(raw) = text
                        .get(start..start + value.len())
                        .filter(|s| *s == value.as_ref())
                    else {
                        continue;
                    };
                    if matches!(scope, Scope::Action) {
                        pins.actions.push((raw, start));
                    } else if let Some(image) = locate(raw, start) {
                        pins.images.push(image);
                    }
                }
                _ => {}
            }
        }
        Ok(pins)
    }

    /// Consume only the collected image references.
    #[must_use]
    pub fn into_image_dependencies(self) -> Vec<dependency_check_updates_core::DependencySpec> {
        crate::to_dependencies(self.images)
    }
}

pub(crate) fn scan(text: &str) -> Vec<ImageLocation> {
    YamlPins::parse(text).unwrap_or_default().images
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    // Compose service, at the indentation Compose files actually use.
    #[case::compose_service(
        "services:\n  db:\n    image: postgres:16-alpine\n",
        "postgres",
        "16-alpine"
    )]
    // Workflow job container / service container.
    #[case::workflow_container(
        "jobs:\n  test:\n    container:\n      image: node:20-alpine\n",
        "node",
        "20-alpine"
    )]
    // Quoting and trailing comments must not bleed into the tag.
    #[case::single_quoted("    image: 'redis:7.4'\n", "redis", "7.4")]
    #[case::double_quoted("    image: \"redis:7.4\"\n", "redis", "7.4")]
    #[case::trailing_comment("    image: redis:7.4  # pinned\n", "redis", "7.4")]
    // List-item form and CRLF endings.
    #[case::list_item("  - image: redis:7.4\n", "redis", "7.4")]
    #[case::crlf("    image: redis:7.4\r\n", "redis", "7.4")]
    // Registry hosts, including a port that must not be read as a tag.
    #[case::registry_host("    image: ghcr.io/org/app:v1.2.3\n", "ghcr.io/org/app", "v1.2.3")]
    #[case::ported_host("    image: localhost:5000/app:1.2\n", "localhost:5000/app", "1.2")]
    fn scan_yields_single_match(
        #[case] yaml: &str,
        #[case] expected_name: &str,
        #[case] expected_tag: &str,
    ) {
        let locations = scan(yaml);
        assert_eq!(locations.len(), 1, "got: {locations:?}");
        assert_eq!(locations[0].name, expected_name);
        assert_eq!(locations[0].tag, expected_tag);
        assert_eq!(
            &yaml[locations[0].tag_start..locations[0].tag_end],
            expected_tag
        );
    }

    #[rstest]
    // `image:` present, but not as a mapping key.
    #[case::inside_comment("    # image: redis:7.4\n")]
    #[case::inside_longer_key("    myimage: redis:7.4\n")]
    #[case::valueless("    image:\n")]
    // Images this tool deliberately leaves alone.
    #[case::latest("    image: redis:latest\n")]
    #[case::no_tag("    image: redis\n")]
    #[case::digest_pin("    image: redis:7.4@sha256:abc123\n")]
    #[case::interpolated("    image: redis:${REDIS_TAG}\n")]
    #[case::compose_env_interpolation("    image: app:${TAG:-latest}\n")]
    fn scan_yields_no_matches(#[case] yaml: &str) {
        let locations = scan(yaml);
        assert!(
            locations.is_empty(),
            "expected no matches, got {locations:?}"
        );
    }

    #[test]
    fn ignore_complex_keys_and_encoded_values_without_losing_subsequent_offsets() {
        let yaml = "? [image, key]\n: redis:1\nservices:\n  a:\n    image: \"redis:\\x37\"\n  b:\n    image: redis:8\n";
        let pins = YamlPins::parse(yaml).unwrap();
        assert_eq!(pins.images.len(), 1);
        assert_eq!(pins.images[0].tag, "8");
    }

    #[test]
    fn only_image_fields_in_services_and_job_containers_are_scanned() {
        let text = "name: 예제\nservices:\n  web:\n    environment:\n      image: postgres:3\n    command: |\n      image: postgres:4\n    'image': 'redis:7'\n  db: { image: postgres:16 }\n";
        let tags: Vec<_> = scan(text)
            .into_iter()
            .map(|i| &text[i.tag_start..i.tag_end])
            .collect();
        assert_eq!(tags, ["7", "16"]);
        let workflow = "jobs:\n  test:\n    container: node:20\n    services:\n      redis:\n        image: redis:7\n    steps:\n      - with:\n          image: redis:8\n";
        assert_eq!(scan(workflow).len(), 2);
    }

    #[test]
    fn scan_records_every_service_at_distinct_offsets() {
        let yaml = concat!(
            "services:\n",
            "  db:\n",
            "    image: postgres:16-alpine\n",
            "  cache:\n",
            "    image: redis:7-alpine\n",
            "  app:\n",
            "    build: .\n",
            "    image: postgres:16-alpine\n",
        );

        let locations = scan(yaml);
        assert_eq!(locations.len(), 3, "got: {locations:?}");
        assert_eq!(locations[0].name, "postgres");
        assert_eq!(locations[1].name, "redis");
        // The repeated image is recorded again at its own offset so the
        // patcher updates both occurrences.
        assert_eq!(locations[2].name, "postgres");
        assert!(locations[0].tag_start < locations[2].tag_start);
        for location in &locations {
            assert_eq!(&yaml[location.tag_start..location.tag_end], location.tag);
        }
    }
}
