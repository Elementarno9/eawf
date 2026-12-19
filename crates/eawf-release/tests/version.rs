use eawf_release::{Channel, ReleaseVersion, VersionError};

#[test]
fn release_channel_dist_tag_prerelease_version_publishes_to_next() -> Result<(), VersionError> {
    for text in [
        "0.1.0-dev.1",
        "0.1.0-rc.1",
        "1.0.0-0",
        "0.1.0-dev.1+build.7",
    ] {
        let channel = text.parse::<ReleaseVersion>()?.channel();
        assert_eq!(channel, Channel::Prerelease, "{text}");
        assert_eq!(channel.npm_dist_tag(), "next", "{text}");
        assert!(channel.is_github_prerelease(), "{text}");
    }
    Ok(())
}

#[test]
fn release_channel_dist_tag_stable_version_publishes_to_latest() -> Result<(), VersionError> {
    for text in ["0.1.0", "1.0.0", "0.0.0", "0.1.0+build.7"] {
        let channel = text.parse::<ReleaseVersion>()?.channel();
        assert_eq!(channel, Channel::Stable, "{text}");
        assert_eq!(channel.npm_dist_tag(), "latest", "{text}");
        assert!(!channel.is_github_prerelease(), "{text}");
    }
    Ok(())
}

#[test]
fn release_channel_dist_tag_workspace_version_parses() -> Result<(), VersionError> {
    let version: ReleaseVersion = env!("CARGO_PKG_VERSION").parse()?;
    let expected = if env!("CARGO_PKG_VERSION").contains('-') {
        Channel::Prerelease
    } else {
        Channel::Stable
    };
    assert_eq!(version.channel(), expected);
    Ok(())
}

#[test]
fn release_channel_dist_tag_refuses_invalid_versions_naming_the_text() {
    for text in [
        "",
        "v0.1.0",
        "v0.1.0-dev.1",
        "0.1",
        "0.1-dev.1",
        "0",
        "0.1.0.dev1",
        "01.0.0",
        "0.1.0-",
        " 0.1.0",
        "0.1.0 ",
    ] {
        let error = text
            .parse::<ReleaseVersion>()
            .expect_err("an invalid version");
        let VersionError::Invalid { text: named, .. } = &error;
        assert_eq!(named, text);
        assert_eq!(error.to_string(), format!("version_invalid: {text}"));
    }
}

#[test]
fn release_channel_dist_tag_version_round_trips_as_its_text() -> Result<(), VersionError> {
    let version: ReleaseVersion = "0.1.0-dev.1".parse()?;
    assert_eq!(version.to_string(), "0.1.0-dev.1");
    let json = serde_json::to_string(&version).expect("serialises");
    assert_eq!(json, "\"0.1.0-dev.1\"");
    let back: ReleaseVersion = serde_json::from_str(&json).expect("deserialises");
    assert_eq!(back, version);
    assert!(serde_json::from_str::<ReleaseVersion>("\"v0.1.0\"").is_err());
    Ok(())
}

#[test]
fn release_channel_dist_tag_channel_serialises_lowercase() {
    for (channel, text) in [
        (Channel::Prerelease, "prerelease"),
        (Channel::Stable, "stable"),
    ] {
        assert_eq!(channel.to_string(), text);
        let json = serde_json::to_string(&channel).expect("serialises");
        assert_eq!(json, format!("\"{text}\""));
        let back: Channel = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(back, channel);
    }
    assert!(serde_json::from_str::<Channel>("\"Stable\"").is_err());
    assert!(serde_json::from_str::<Channel>("\"beta\"").is_err());
}
