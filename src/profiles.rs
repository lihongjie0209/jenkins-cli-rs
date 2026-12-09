use std::{io::Write, path::Path};

use anyhow::{Context, Result, ensure};

use crate::{
    cli::ProfileCommand,
    config::{self, Config, validate_name},
};

pub fn execute(command: &ProfileCommand, path: &Path, selected: Option<&str>) -> Result<()> {
    match command {
        ProfileCommand::Path => println!("{}", path.display()),
        ProfileCommand::List { json } => {
            let config = config::load(path)?;
            if *json {
                let profiles: Vec<_> = config
                    .profiles
                    .iter()
                    .map(|(name, p)| {
                        serde_json::json!({
                            "name": name, "url": p.url, "transport": p.transport,
                            "current": config.current_profile.as_ref() == Some(name),
                            "default": config.default_profile.as_ref() == Some(name),
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&profiles)?);
            } else {
                println!("   NAME\tURL\tTRANSPORT");
                for (name, profile) in &config.profiles {
                    let current = if config.current_profile.as_ref() == Some(name) {
                        '*'
                    } else {
                        ' '
                    };
                    let default = if config.default_profile.as_ref() == Some(name) {
                        '+'
                    } else {
                        ' '
                    };
                    println!(
                        "{current}{default} {name}\t{}\t{}",
                        profile.url,
                        serde_json::to_value(profile.transport)?
                            .as_str()
                            .unwrap_or("auto")
                    );
                }
            }
        }
        ProfileCommand::Show { name } => {
            let config = config::load(path)?;
            let (_, profile) = config
                .select(name.as_deref().or(selected))?
                .context("no profile selected")?;
            print!("{}", toml::to_string_pretty(profile)?);
        }
        ProfileCommand::Current => {
            let config = config::load(path)?;
            let (name, _) = config.select(selected)?.context("no profile selected")?;
            println!("{name}");
        }
        ProfileCommand::Add(args) | ProfileCommand::Set(args) => {
            validate_name(&args.name)?;
            let profile = args.profile()?;
            config::update(path, |config| {
                if matches!(command, ProfileCommand::Add(_)) {
                    ensure!(
                        !config.profiles.contains_key(&args.name),
                        "profile '{}' already exists; use profile set",
                        args.name
                    );
                } else {
                    config.require(&args.name)?;
                }
                config.profiles.insert(args.name.clone(), profile);
                if args.activate {
                    activate(config, &args.name);
                }
                if args.default {
                    config.default_profile = Some(args.name.clone());
                }
                Ok(())
            })?;
        }
        ProfileCommand::Use { name } => config::update(path, |config| {
            let name = if name == "-" {
                config
                    .previous_profile
                    .as_deref()
                    .context("no previous profile")?
                    .to_owned()
            } else {
                name.clone()
            };
            config.require(&name)?;
            activate(config, &name);
            Ok(())
        })?,
        ProfileCommand::UnsetCurrent => config::update(path, |config| {
            config.previous_profile = config.current_profile.take();
            Ok(())
        })?,
        ProfileCommand::SetDefault { name } => config::update(path, |config| {
            config.require(name)?;
            config.default_profile = Some(name.clone());
            Ok(())
        })?,
        ProfileCommand::UnsetDefault => config::update(path, |config| {
            config.default_profile = None;
            Ok(())
        })?,
        ProfileCommand::Rename { name, new_name } => config::update(path, |config| {
            validate_name(new_name)?;
            ensure!(
                !config.profiles.contains_key(new_name),
                "profile '{new_name}' already exists"
            );
            let profile = config
                .profiles
                .remove(name)
                .with_context(|| format!("profile '{name}' does not exist"))?;
            config.profiles.insert(new_name.clone(), profile);
            for reference in [
                &mut config.current_profile,
                &mut config.default_profile,
                &mut config.previous_profile,
            ] {
                if reference.as_deref() == Some(name) {
                    *reference = Some(new_name.clone());
                }
            }
            Ok(())
        })?,
        ProfileCommand::Remove { name, force } => config::update(path, |config| {
            config.require(name)?;
            let in_use = config.current_profile.as_ref() == Some(name)
                || config.default_profile.as_ref() == Some(name);
            ensure!(
                !in_use || *force,
                "profile '{name}' is current/default; use --force to remove and clear those references"
            );
            config.profiles.remove(name);
            for reference in [
                &mut config.current_profile,
                &mut config.default_profile,
                &mut config.previous_profile,
            ] {
                if reference.as_deref() == Some(name) {
                    *reference = None;
                }
            }
            Ok(())
        })?,
    }
    std::io::stdout().flush()?;
    Ok(())
}

fn activate(config: &mut Config, name: &str) {
    if config.current_profile.as_deref() != Some(name) {
        config.previous_profile = config.current_profile.replace(name.to_owned());
    }
}
