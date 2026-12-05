use rusterisk_config::{Application, Config, ConfigError};
use std::path::Path;

#[test]
fn loopback_extensions_route_to_registered_phones_and_the_calls_app() -> Result<(), ConfigError> {
    let config = Config::load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config"))?;
    let program = &config.dialplan;
    let application = |number: &str| {
        program
            .position("internal", number, 1)
            .map(|position| &program.steps[usize::from(position)].application)
    };
    for (number, destination) in [("101", "PJSIP/alice"), ("102", "PJSIP/bob")] {
        assert!(
            matches!(application(number), Some(Application::Dial { destinations, .. }) if destinations == &[destination]),
            "extension {number} must dial {destination}"
        );
    }
    assert!(matches!(
        application("100"),
        Some(Application::Stasis { application, arguments }) if application == "calls" && arguments.is_empty()
    ));
    Ok(())
}

#[test]
fn test_line_rings_two_desks_and_offers_a_third_phone_and_an_outbound_number() -> std::io::Result<()>
{
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
    let directory = tempfile::tempdir()?;
    for name in ["http.conf", "ari.conf", "rtp.conf"] {
        std::fs::copy(base.join(name), directory.path().join(name))?;
    }
    for name in ["pjsip.conf", "extensions.conf"] {
        let mut text = std::fs::read_to_string(base.join(name))?;
        text.push_str(&std::fs::read_to_string(
            base.join(format!("test-line-{name}")),
        )?);
        std::fs::write(directory.path().join(name), text)?;
    }
    let config = Config::load(directory.path()).map_err(std::io::Error::other)?;
    for (context, number, priority, targets) in [
        ("from-line", "5550101", 1, &["PJSIP/alice", "PJSIP/bob"][..]),
        ("from-line", "5550101", 2, &["PJSIP/charlie"]),
        ("internal", "103", 1, &["PJSIP/charlie"]),
        ("internal", "901", 1, &["PJSIP/5551200@gateway"]),
    ] {
        let index = config
            .dialplan
            .position(context, number, priority)
            .ok_or_else(|| std::io::Error::other("Missing test line route"))?;
        assert!(
            matches!(&config.dialplan.steps[usize::from(index)].application, Application::Dial { destinations, .. } if destinations == targets)
        );
    }
    for account in ["alice", "bob", "charlie", "gateway"] {
        assert!(config.auth.iter().any(|auth| auth.username == account));
    }
    Ok(())
}
