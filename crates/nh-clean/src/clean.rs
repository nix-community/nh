use std::{
  collections::{BTreeMap, HashMap},
  ffi::OsStr,
  fmt,
  fs::Metadata,
  io::{self, ErrorKind},
  os::unix::fs::MetadataExt,
  path::{Path, PathBuf},
  sync::LazyLock,
  time::SystemTime,
};

use misstep::{OptionExt, Result, ResultExt, bail, report};
use nh_core::{
  command::{Command, CommandKind, ElevationStrategy, NixCommand},
  util::{NixVariant, get_nix_variant},
};
use nh_static::{EnvVars, paths};
use nix::{
  errno::Errno,
  fcntl::AtFlags,
  unistd::{AccessFlags, Uid, access, faccessat},
};
use regex::Regex;
use tracing::{Level, debug, info, instrument, span, warn};
use walkdir::WalkDir;
use yansi::{Color, Paint};

// Nix impl:
// https://github.com/NixOS/nix/blob/master/src/nix-collect-garbage/nix-collect-garbage.cc

static DIRENV_REGEX: LazyLock<Regex> = LazyLock::new(|| {
  #[allow(clippy::expect_used)]
  Regex::new(r".*/(?:\.direnv|direnv/layouts)/.*")
    .expect("Failed to compile direnv regex")
});

static GENERATION_REGEX: LazyLock<Regex> = LazyLock::new(|| {
  #[allow(clippy::expect_used)]
  Regex::new(r"^(.*)-(\d+)-link$").expect("Failed to compile generation regex")
});

static RESULT_LINK_REGEX: LazyLock<Regex> = LazyLock::new(|| {
  #[allow(clippy::expect_used)]
  Regex::new(r"^result(-.*)?$").expect("Failed to compile result link regex")
});

static LIX_BUILD_DIR_REGEX: LazyLock<Regex> = LazyLock::new(|| {
  #[allow(clippy::expect_used)]
  Regex::new(r"\A[0-7][0123456789abcdfghijklmnpqrsvwxyz]{25}\z")
    .expect("Failed to compile Lix build directory regex")
});

static NIX_BUILD_DIR_REGEX: LazyLock<Regex> = LazyLock::new(|| {
  #[allow(clippy::expect_used)]
  Regex::new(r"\Anix-[0-9]+-[0-9]+\z")
    .expect("Failed to compile Nix build directory regex")
});

#[derive(Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
struct Generation {
  number:        u32,
  last_modified: SystemTime,
  path:          PathBuf,
}

type ToBeRemoved = bool;
// BTreeMap to automatically sort generations by id
type GenerationsTagged = BTreeMap<Generation, ToBeRemoved>;
type ProfilesTagged = HashMap<PathBuf, GenerationsTagged>;

#[derive(Debug)]
struct GcRootTagged {
  src: PathBuf,
  dst: PathBuf,
  tbr: ToBeRemoved,
}

struct RetainedBuild {
  path:     PathBuf,
  metadata: Metadata,
  tbr:      ToBeRemoved,
}

/// Filter paths to only include existing directories, logging warnings for
/// missing ones
fn filter_existing_dirs<I>(paths: I) -> impl Iterator<Item = PathBuf>
where
  I: IntoIterator<Item = PathBuf>,
{
  paths.into_iter().filter_map(|path| {
    if path.is_dir() {
      Some(path)
    } else {
      warn!("Profiles directory not found, skipping: {}", path.display());
      None
    }
  })
}

/// Options shared by every clean target.
#[derive(Debug, Clone)]
pub struct CleanOptions {
  pub keep:              u32,
  pub keep_since:        humantime::Duration,
  pub delete_current:    bool,
  pub dry:               bool,
  pub ask:               bool,
  pub no_gc:             bool,
  pub no_profiles:       bool,
  pub no_gcroots:        bool,
  pub no_builds:         bool,
  pub no_direnv:         bool,
  pub optimise:          bool,
  pub max:               Option<String>,
  pub keep_one:          bool,
  pub cross_filesystems: bool,
}

/// Which profiles to clean.
#[derive(Debug, Clone)]
pub enum CleanTarget {
  /// All profiles
  All,
  /// The current user's profiles
  User,
  /// A specific profile
  Profile(PathBuf),
}

impl CleanTarget {
  /// Run the clean operation for the selected target.
  ///
  /// # Errors
  ///
  /// Returns an error if any IO, Nix, or environment operation fails.
  ///
  /// # Panics
  ///
  /// Panics if the current user's UID cannot be resolved to a user. For
  /// example, if  `User::from_uid(uid)` returns `None`.
  pub fn run(
    self,
    options: &CleanOptions,
    elevate: ElevationStrategy,
  ) -> Result<()> {
    let mut profiles = Vec::new();
    let mut gcroots_tagged = Vec::new();
    let now = SystemTime::now();
    let mut is_profile_clean = false;

    // What profiles to clean depending on the call mode
    let uid = nix::unistd::Uid::effective();
    match self {
      Self::Profile(profile) => {
        if !options.no_profiles {
          profiles.push(profile);
        }
        is_profile_clean = true;
      },
      Self::All => {
        if !uid.is_root() {
          nh_core::util::self_elevate(elevate);
        }

        if !options.no_profiles {
          let paths_to_check = [
            PathBuf::from("/nix/var/nix/profiles"),
            PathBuf::from("/nix/var/nix/profiles/per-user"),
          ];

          profiles.extend(filter_existing_dirs(paths_to_check).flat_map(
            |path| {
              if path.ends_with("per-user") {
                path
                  .read_dir()
                  .map(|read_dir| {
                    read_dir
                      .filter_map(std::result::Result::ok)
                      .map(|entry| entry.path())
                      .filter(|path| path.is_dir())
                      .flat_map(profiles_in_dir)
                      .collect::<Vec<_>>()
                  })
                  .unwrap_or_default()
              } else {
                profiles_in_dir(path)
              }
            },
          ));

          // Most unix systems start regular users at uid 1000+, but macos is
          // special at 501+ https://en.wikipedia.org/wiki/User_identifier
          let uid_min = if cfg!(target_os = "macos") { 501 } else { 1000 };
          let uid_max = uid_min + 100;
          debug!("Scanning XDG profiles for users 0, {uid_min}-{uid_max}");

          // Check root user (uid 0)
          if let Some(user) =
            nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(0))?
          {
            debug!(?user, "Adding XDG profiles for root user");
            let user_profiles_path = user.dir.join(".local/state/nix/profiles");
            if user_profiles_path.is_dir() {
              profiles.extend(profiles_in_dir(user_profiles_path));
            }
          }

          // Check regular users in the expected range
          for uid in uid_min..uid_max {
            if let Some(user) =
              nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))?
            {
              debug!(?user, "Adding XDG profiles for user");
              let user_profiles_path =
                user.dir.join(".local/state/nix/profiles");
              if user_profiles_path.is_dir() {
                profiles.extend(profiles_in_dir(user_profiles_path));
              }
            }
          }
        }
      },
      Self::User => {
        if uid.is_root() {
          bail!("nh clean user: don't run me as root!");
        }
        if !options.no_profiles {
          let user = nix::unistd::User::from_uid(uid)?
            .with_context(|| format!("User not found for uid {uid}"))?;
          let home_dir = PathBuf::from(std::env::var(EnvVars::HOME)?);

          let paths_to_check = [
            home_dir.join(".local/state/nix/profiles"),
            PathBuf::from("/nix/var/nix/profiles/per-user").join(&user.name),
          ];

          profiles.extend(
            filter_existing_dirs(paths_to_check).flat_map(profiles_in_dir),
          );

          if profiles.is_empty() {
            warn!(
              "No active profile directories found for the current user. \
               Skipping profile cleanup."
            );
          }
        }
      },
    }

    let build_dirs = if !is_profile_clean && !options.no_builds {
      retained_build_dirs(options.keep_since.into(), uid)?
    } else {
      Vec::new()
    };

    // Use mutation to raise errors as they come
    let mut profiles_tagged = ProfilesTagged::new();
    for p in profiles {
      profiles_tagged.insert(
        p.clone(),
        cleanable_generations(
          &p,
          options.keep,
          options.keep_since,
          options.delete_current,
        )?,
      );
    }

    // Query gcroots
    let regexes = &[&*DIRENV_REGEX][..usize::from(!options.no_direnv)];
    let mut orphan_gcroots: Vec<PathBuf> = Vec::new();

    if !is_profile_clean && !options.no_gcroots {
      let dirfd = nix::fcntl::open(
        ".",
        nix::fcntl::OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
      )?;

      for entry in WalkDir::new("/nix/var/nix/gcroots")
        .follow_links(false)
        .same_file_system(!options.cross_filesystems)
        .into_iter()
        .filter_map(|e| {
          e.map_err(|err| {
            warn!(?err, "gcroot walk error");
          })
          .ok()
        })
        .filter(|e| e.path().is_symlink())
      {
        let src = entry.path().to_path_buf();
        let dst = src.read_link().context("Reading symlink destination")?;
        let span = span!(Level::TRACE, "gcroot detection", ?dst);
        let _entered = span.enter();
        debug!(?src);

        if !dst.is_symlink() && !dst.exists() {
          debug!(
            ?src,
            "gcroot is orphaned (dst missing), tagging for removal"
          );
          orphan_gcroots.push(src);
          continue;
        }

        match faccessat(
          &dirfd,
          &dst,
          AccessFlags::F_OK | AccessFlags::W_OK,
          AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
          Ok(()) => {
            if dst.metadata().is_err() {
              // A live root's target is never aged out. It's only removed once
              // it is provably dead (which is how Nix's own indirect-gcroot
              // semantics work.) This check must run for every gcroot, not just
              // ones matching the age-based cleanup filter below.
              debug!(?dst, "gcroot target already GC'd, tagging for removal");
              gcroots_tagged.push(GcRootTagged {
                src,
                dst,
                tbr: true,
              });
              continue;
            }

            if !gcroot_matches_filter(&src, &dst, regexes) {
              debug!("dst doesn't match any gcroot filter, skipping");
              continue;
            }

            if options.keep_one && DIRENV_REGEX.is_match(&dst.to_string_lossy())
            {
              gcroots_tagged.push(GcRootTagged {
                src,
                dst,
                tbr: false,
              });
            } else {
              let dur = now.duration_since(
                dst
                  .symlink_metadata()
                  .context("Reading gcroot metadata")?
                  .modified()?,
              );
              debug!(?dur);
              match dur {
                Err(err) => {
                  warn!(?err, ?now, "Failed to compare time!");
                },
                Ok(val) if val <= options.keep_since.into() => {
                  gcroots_tagged.push(GcRootTagged {
                    src,
                    dst,
                    tbr: false,
                  });
                },
                Ok(_) => {
                  gcroots_tagged.push(GcRootTagged {
                    src,
                    dst,
                    tbr: true,
                  });
                },
              }
            }
          },
          Err(Errno::ENOENT) => {
            debug!(
              ?src,
              "gcroot is orphaned (dst missing), tagging for removal"
            );
            orphan_gcroots.push(src);
          },
          Err(errno @ (Errno::EACCES | Errno::EROFS | Errno::EPERM)) => {
            debug!(?errno, ?dst, "gcroot target not writable, skipping");
          },
          Err(errno) => {
            return Err(report!(errno).context(format_args!(
              "Checking access for gcroot {}, unknown error",
              dst.display()
            )));
          },
        }
      }
    }

    // Present the user the information about the paths to clean
    println!();
    println!("{}", Paint::new("Welcome to nh clean").bold());
    if options.no_profiles {
      println!("Skipping all profile generations");
    } else {
      println!(
        "Keeping {} generation(s)",
        Paint::new(options.keep).fg(Color::Green)
      );
    }
    println!(
      "Keeping paths newer than {}",
      Paint::new(options.keep_since).fg(Color::Green)
    );
    if options.keep_one {
      println!("Keeping all active direnv gcroots");
    }
    if options.no_direnv {
      println!("Skipping all direnv gcroots");
    }
    if options.no_builds {
      println!("Skipping retained build directories");
    }
    println!();
    println!("legend:");
    println!(
      "{}: path regular expression to be matched",
      Paint::new("RE").fg(Color::Magenta)
    );
    println!("{}: path to be kept", Paint::new("OK").fg(Color::Green));
    println!("{}: path to be removed", Paint::new("DEL").fg(Color::Red));
    println!();
    if !orphan_gcroots.is_empty() {
      println!("{}", Paint::new("orphaned gcroots").fg(Color::Blue).bold());
      for path in &orphan_gcroots {
        println!(
          "- {} {}",
          Paint::new("DEL").fg(Color::Red),
          path.to_string_lossy()
        );
      }
      println!();
    }
    if !gcroots_tagged.is_empty() {
      println!("{}", Paint::new("gcroots").fg(Color::Blue).bold());
      for re in regexes {
        println!("- {}  {}", Paint::new("RE").fg(Color::Magenta), re.as_str());
      }
      println!(
        "- {}  /nix/store direct children",
        Paint::new("RE").fg(Color::Magenta)
      );
      for gcroot in &gcroots_tagged {
        if gcroot.tbr {
          println!(
            "- {} {}",
            Paint::new("DEL").fg(Color::Red),
            gcroot.dst.to_string_lossy()
          );
        } else {
          println!(
            "- {} {}",
            Paint::new("OK ").fg(Color::Green),
            gcroot.dst.to_string_lossy()
          );
        }
      }
      println!();
    }
    if !build_dirs.is_empty() {
      println!(
        "{}",
        Paint::new("retained build directories")
          .fg(Color::Blue)
          .bold()
      );
      for build in &build_dirs {
        let status = if build.tbr {
          Paint::new("DEL").fg(Color::Red)
        } else {
          Paint::new("OK ").fg(Color::Green)
        };
        println!("- {} {}", status, build.path.display());
      }
      println!();
    }
    for (profile, generations_tagged) in &profiles_tagged {
      println!(
        "{}",
        Paint::new(profile.to_string_lossy()).fg(Color::Blue).bold()
      );
      for (generation, tbr) in generations_tagged.iter().rev() {
        if *tbr {
          println!(
            "- {} {}",
            Paint::new("DEL").fg(Color::Red),
            generation.path.to_string_lossy()
          );
        } else {
          println!(
            "- {} {}",
            Paint::new("OK ").fg(Color::Green),
            generation.path.to_string_lossy()
          );
        }
      }
      println!();
    }

    // Clean the paths
    if options.ask
      && !nh_core::util::confirm("Confirm the cleanup plan?", false)?
    {
      bail!("User rejected the cleanup plan");
    }

    if !options.dry {
      for build in &build_dirs {
        if build.tbr {
          remove_build_dir_nofail(build, get_nix_variant());
        }
      }

      for gcroot in &gcroots_tagged {
        if gcroot.tbr {
          remove_path_nofail(gcroot_path_to_remove(gcroot));
        }
      }

      for path in &orphan_gcroots {
        remove_path_nofail(path);
      }

      for (profile, generations_tagged) in &profiles_tagged {
        remove_tagged_generations(
          profile,
          generations_tagged,
          options.delete_current,
        )?;
      }
    }

    if !options.no_gc {
      let mut gc_args = vec!["gc"];
      if let Some(ref max) = options.max {
        gc_args.push("--max");
        gc_args.push(max.as_str());
      }
      let (binary, command_args, _) = NixCommand::new(CommandKind::Store)
        .args(gc_args)
        .into_parts();
      Command::new(binary)
        .args(command_args)
        .dry(options.dry)
        .message("Performing garbage collection on the nix store")
        .show_output(true)
        .with_required_env()
        .run()?;
    }

    if options.optimise {
      let (binary, command_args, _) =
        NixCommand::nix_store().arg("--optimise").into_parts();
      Command::new(binary)
        .args(command_args)
        .dry(options.dry)
        .message("Optimising the nix store")
        .show_output(true)
        .with_required_env()
        .run()?;
    }

    Ok(())
  }
}

#[instrument(ret, level = "debug")]
fn profiles_in_dir<P: AsRef<Path> + fmt::Debug>(dir: P) -> Vec<PathBuf> {
  let mut res = Vec::new();
  let dir = dir.as_ref();

  match dir.read_dir() {
    Ok(read_dir) => {
      for entry in read_dir {
        match entry {
          Ok(e) => {
            let path = e.path();

            if let Ok(dst) = path.read_link() {
              let name = if let Some(f) = dst.file_name() {
                f.to_string_lossy()
              } else {
                warn!("Failed to get filename for {dst:?}");
                continue;
              };

              if GENERATION_REGEX.captures(&name).is_some() {
                res.push(path);
              }
            }
          },
          Err(error) => {
            warn!(?dir, ?error, "Failed to read folder element");
          },
        }
      }
    },
    Err(error) => {
      warn!(?dir, ?error, "Failed to read profiles directory");
    },
  }

  res
}

fn selected_generation(profile: &Path) -> Result<Option<PathBuf>> {
  profile
    .read_link()
    .map(Some)
    .recover_if::<io::Error, _>(|error| {
      matches!(error.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput)
        .then_some(None)
    })
    .context("Reading selected profile generation")
}

fn remove_tagged_generations(
  profile: &Path,
  generations: &GenerationsTagged,
  delete_current: bool,
) -> Result<()> {
  for (generation, tbr) in generations.iter().rev() {
    if !tbr {
      continue;
    }
    if !delete_current
      && selected_generation(profile)?
        .as_ref()
        .is_some_and(|target| target.file_name() == generation.path.file_name())
    {
      info!(?profile, ?generation, "Skipping newly selected generation");
      continue;
    }
    remove_path_nofail(&generation.path);
  }
  Ok(())
}

fn profile_generations(profile: &Path) -> Result<GenerationsTagged> {
  let name = profile
    .file_name()
    .context("Checking profile's name")?
    .to_str()
    .context("Profile name is not valid UTF-8")?;
  let mut result = GenerationsTagged::new();

  for entry in profile
    .parent()
    .context("Reading profile's parent dir")?
    .read_dir()
    .context("Reading profile's generations")?
  {
    let path = entry?.path();
    let captures = {
      let file_name = path.file_name().context("Failed to get filename")?;
      let file_name_str =
        file_name.to_str().context("Filename is not valid UTF-8")?;
      GENERATION_REGEX.captures(file_name_str)
    };

    if let Some(caps) = captures {
      if caps
        .get(1)
        .is_some_and(|profile_name| profile_name.as_str() != name)
      {
        continue;
      }
      if let Some(number) = caps.get(2) {
        let last_modified = path
          .symlink_metadata()
          .context("Checking symlink metadata")?
          .modified()
          .context("Reading modified time")?;

        result.insert(
          Generation {
            number: number
              .as_str()
              .parse::<u32>()
              .context("Failed to parse generation number")?,
            last_modified,
            path,
          },
          true,
        );
      }
    }
  }

  Ok(result)
}

#[instrument(err, level = "debug")]
fn cleanable_generations(
  profile: &Path,
  keep: u32,
  keep_since: humantime::Duration,
  delete_current: bool,
) -> Result<GenerationsTagged> {
  let mut result = profile_generations(profile)?;
  let selected = if delete_current {
    None
  } else {
    selected_generation(profile)?
  };

  let now = SystemTime::now();
  for (generation, tbr) in &mut result {
    if selected
      .as_ref()
      .is_some_and(|target| target.file_name() == generation.path.file_name())
    {
      *tbr = false;
      continue;
    }

    match now.duration_since(generation.last_modified) {
      Err(err) => {
        warn!(?err, ?now, ?generation, "Failed to compare time!");
      },
      Ok(val) if val <= keep_since.into() => {
        *tbr = false;
      },
      Ok(_) => {},
    }
  }

  for (_, tbr) in result.iter_mut().rev().take(keep as _) {
    *tbr = false;
  }

  debug!("{:#?}", result);
  Ok(result)
}

fn is_nix_store_direct_child(path: &Path) -> bool {
  path
    .strip_prefix("/nix/store")
    .is_ok_and(|suffix| suffix.components().count() == 1)
}

fn gcroot_matches_filter(src: &Path, dst: &Path, regexes: &[&Regex]) -> bool {
  let resolved_dst = if dst.is_symlink() {
    dst.read_link().unwrap_or_else(|_| dst.to_path_buf())
  } else {
    dst.to_path_buf()
  };

  regexes
    .iter()
    .any(|next| next.is_match(&dst.to_string_lossy()))
    || (is_auto_gcroot_entry(src)
      && is_nix_store_direct_child(&resolved_dst)
      && is_build_result_link(dst))
}

fn is_auto_gcroot_entry(path: &Path) -> bool {
  path.starts_with(paths::AUTO_GCROOTS)
}

/// Whether `path`'s basename looks like an ephemeral `nix build` result
/// symlink (`result`, `result-dev`, etc.), as opposed to a live indirect
/// gcroot such as home-manager's `current-home` or `current-system`. Only
/// paths matching this are subject to age-based (`--keep-since`) cleanup;
/// anything else that resolves straight into `/nix/store` is left alone
/// unless it becomes orphaned.
fn is_build_result_link(path: &Path) -> bool {
  path
    .file_name()
    .and_then(|name| name.to_str())
    .is_some_and(|name| RESULT_LINK_REGEX.is_match(name))
}

fn gcroot_path_to_remove(gcroot: &GcRootTagged) -> &Path {
  &gcroot.src
}

fn retained_build_dirs(
  keep_since: std::time::Duration,
  uid: Uid,
) -> Result<Vec<RetainedBuild>> {
  if !uid.is_root() {
    return Ok(Vec::new());
  }
  let variant = get_nix_variant();
  if *variant != NixVariant::Lix {
    return cleanable_build_dirs(
      Path::new("/nix/var/nix/builds"),
      keep_since,
      variant,
    );
  }

  match lix_build_dir() {
    Ok(Some(dir)) => cleanable_build_dirs(&dir, keep_since, variant),
    Ok(None) => Ok(Vec::new()),
    Err(err) => {
      warn!("Skipping retained Lix build directories: {err}");
      Ok(Vec::new())
    },
  }
}

fn lix_build_dir() -> Result<Option<PathBuf>> {
  let (binary, args, _) = NixCommand::raw()
    .args([
      "--extra-experimental-features",
      "nix-command",
      "config",
      "show",
      "build-dir",
    ])
    .into_parts();
  // Self-elevation forwards the caller's Nix configuration. Only system
  // configuration may choose where root recursively removes builds.
  let output = std::process::Command::new(binary)
    .args(args)
    .env_remove(EnvVars::NIX_CONFIG)
    .env_remove("NIX_CONF_DIR")
    .env_remove("NIX_STATE_DIR")
    .env(EnvVars::NIX_USER_CONF_FILES, "/dev/null")
    .output()
    .context("Running nix config show build-dir")?;
  if !output.status.success() {
    bail!(
      "nix config show build-dir failed: {}",
      String::from_utf8_lossy(&output.stderr).trim()
    );
  }
  let value =
    String::from_utf8(output.stdout).context("Reading Lix build-dir")?;
  resolve_lix_build_dir(&value)
}

fn resolve_lix_build_dir(output: &str) -> Result<Option<PathBuf>> {
  let value = output.strip_suffix('\n').unwrap_or(output);
  if value.is_empty() {
    // Legacy Lix fallback directories lack a reliable retention marker.
    return Ok(None);
  }
  let dir = Path::new(value);
  if !dir.is_absolute() {
    bail!("Lix build-dir is not an absolute path: {}", dir.display());
  }
  let dir = match dir.canonicalize() {
    Ok(dir) => dir,
    Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
    Err(err) => {
      return Err(
        report!(err)
          .context(format_args!("Opening Lix build-dir {}", dir.display())),
      );
    },
  };
  let metadata = dir.metadata().context("Reading Lix build-dir metadata")?;
  if dir.parent().is_none()
    || !metadata.is_dir()
    || metadata.mode() & 0o022 != 0
  {
    bail!("Unsafe Lix build-dir: {}", dir.display());
  }
  Ok(Some(dir))
}

#[instrument(err, level = "debug")]
fn cleanable_build_dirs(
  dir: &Path,
  keep_since: std::time::Duration,
  variant: &NixVariant,
) -> Result<Vec<RetainedBuild>> {
  let entries = match dir.read_dir().and_then(|entries| {
    access(dir, AccessFlags::X_OK)?;
    Ok(entries)
  }) {
    Ok(entries) => entries,
    Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(err) if err.kind() == ErrorKind::PermissionDenied => {
      warn!(
        ?dir,
        "Cannot read or search build directory root; skipping build cleanup"
      );
      return Ok(Vec::new());
    },
    Err(err) => {
      return Err(report!(err).context("Reading retained build directories"));
    },
  };
  let root = match dir.symlink_metadata() {
    Ok(root) => root,
    Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(err) => {
      return Err(report!(err).context("Reading build root metadata"));
    },
  };
  if !root.is_dir() || root.uid() != 0 || root.mode() & 0o022 != 0 {
    warn!(
      ?dir,
      "Untrusted build directory root; skipping build cleanup"
    );
    return Ok(Vec::new());
  }
  let now = SystemTime::now();
  let mut paths = Vec::new();
  for entry in entries {
    let entry = entry.context("Reading build directory entry")?;
    let path = entry.path();
    let Some(metadata) = retained_build_metadata(&path, variant)
      .with_context(|| format!("Checking retention of {}", path.display()))?
    else {
      continue;
    };
    let tbr = match now.duration_since(
      metadata
        .modified()
        .context("Reading build directory modified time")?,
    ) {
      Err(err) => {
        warn!(?err, ?now, ?path, "Failed to compare time!");
        false
      },
      Ok(age) => age > keep_since,
    };
    debug!(?path, tbr, "Tagged retained build directory");
    paths.push(RetainedBuild {
      path,
      metadata,
      tbr,
    });
  }
  Ok(paths)
}

fn retained_work_dir(variant: &NixVariant, name: &str) -> Option<&'static str> {
  match variant {
    NixVariant::Lix
      if cfg!(target_os = "linux") && LIX_BUILD_DIR_REGEX.is_match(name) =>
    {
      Some("b")
    },
    NixVariant::Nix | NixVariant::Determinate
      if NIX_BUILD_DIR_REGEX.is_match(name) =>
    {
      Some("build")
    },
    _ => None,
  }
}

fn retained_build_metadata(
  path: &Path,
  variant: &NixVariant,
) -> io::Result<Option<Metadata>> {
  let Some(work_dir) = path
    .file_name()
    .and_then(OsStr::to_str)
    .and_then(|name| retained_work_dir(variant, name))
  else {
    return Ok(None);
  };
  let check = || -> io::Result<_> {
    let wrapper = path.symlink_metadata()?;
    if !wrapper.is_dir() {
      return Ok(None);
    }
    let work = path.join(work_dir).symlink_metadata()?;
    Ok(
      (work.is_dir()
        && is_retained_wrapper(wrapper.mode(), wrapper.uid(), work.uid()))
      .then_some(wrapper),
    )
  };
  match check() {
    Err(err)
      if matches!(
        err.kind(),
        ErrorKind::NotFound | ErrorKind::PermissionDenied
      ) =>
    {
      Ok(None)
    },
    result => result,
  }
}

const fn is_retained_wrapper(
  mode: u32,
  wrapper_owner: u32,
  work_owner: u32,
) -> bool {
  // The builder runs under a dedicated UID and cannot chmod the wrapper.
  // Nix and Lix set the wrapper to 0755 when retaining a finished build.
  wrapper_owner == 0 && work_owner != 0 && mode & 0o7777 == 0o755
}

fn remove_build_dir_nofail(build: &RetainedBuild, variant: &NixVariant) {
  let path = &build.path;
  let removal = match retained_build_metadata(path, variant) {
    Ok(Some(current))
      if current.dev() == build.metadata.dev()
        && current.ino() == build.metadata.ino() =>
    {
      info!("Removing {}", path.display());
      std::fs::remove_dir_all(path)
    },
    Ok(_) => return,
    Err(err) => Err(err),
  };
  let Err(err) = removal else {
    return;
  };
  if err.kind() == ErrorKind::NotFound {
    return;
  }

  warn!(?path, "Build removal failed: {err}");
}

fn remove_path_nofail(path: &Path) {
  info!("Removing {}", path.to_string_lossy());
  if let Err(err) = std::fs::remove_file(path) {
    warn!(?path, ?err, "Failed to remove path");
  }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
  use std::{fs, os::unix::fs::symlink, time::Duration};

  use super::*;

  #[test]
  fn empty_lix_build_dir_is_skipped() {
    for output in ["", "\n"] {
      assert!(resolve_lix_build_dir(output).unwrap().is_none());
    }
  }

  #[test]
  fn configured_lix_build_dir_is_resolved() {
    let build_root = tempfile::tempdir().expect("tempdir");
    let output = format!("{}\n", build_root.path().display());
    let resolved =
      resolve_lix_build_dir(&output).expect("resolve build directory");
    assert_eq!(resolved, Some(build_root.path().canonicalize().unwrap()));
  }

  #[test]
  fn unsafe_lix_build_dirs_are_rejected() {
    use std::os::unix::fs::PermissionsExt;

    let shared = tempfile::tempdir().expect("tempdir");
    fs::set_permissions(shared.path(), fs::Permissions::from_mode(0o1777))
      .expect("make shared temporary directory");
    assert!(resolve_lix_build_dir(shared.path().to_str().unwrap()).is_err());
    assert!(resolve_lix_build_dir("relative").is_err());
  }

  #[test]
  fn missing_lix_build_dir_is_skipped() {
    let shared = tempfile::tempdir().expect("tempdir");
    let missing = shared.path().join("missing");
    assert!(
      resolve_lix_build_dir(missing.to_str().unwrap())
        .expect("missing root is skipped")
        .is_none()
    );
  }

  #[test]
  fn build_cleanup_skips_unreadable_root() {
    use std::os::unix::fs::PermissionsExt;

    let uid = Uid::effective();
    if uid.is_root() {
      return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir(dir.path().join("nix-retained")).expect("create build");
    for mode in [0o000, 0o400] {
      fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode))
        .expect("make build root inaccessible");
      let result =
        cleanable_build_dirs(dir.path(), Duration::ZERO, &NixVariant::Nix);
      fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
        .expect("restore permissions for tempdir cleanup");
      assert_eq!(result.expect("skip inaccessible root").len(), 0);
    }
  }

  #[test]
  fn wrapper_ownership_and_mode() {
    const ROOT_UID: u32 = 0;
    const BUILD_USER_UID: u32 = 1000;

    for (wrapper_mode, wrapper_uid, work_dir_uid, expected_retained) in [
      (0o755, ROOT_UID, BUILD_USER_UID, true),
      (0o700, ROOT_UID, BUILD_USER_UID, false),
      (0o710, ROOT_UID, BUILD_USER_UID, false),
      (0o775, ROOT_UID, BUILD_USER_UID, false),
      (0o755, BUILD_USER_UID, BUILD_USER_UID, false),
      (0o755, ROOT_UID, ROOT_UID, false),
    ] {
      assert_eq!(
        is_retained_wrapper(wrapper_mode, wrapper_uid, work_dir_uid),
        expected_retained,
        "{wrapper_mode:o}: wrapper UID {wrapper_uid}, work UID {work_dir_uid}"
      );
    }
  }

  #[test]
  fn retained_build_names() {
    let nix_wrapper = "nix-123-456";
    let lix_wrapper = "4cx1nsg3qab3jxck5wllqyrdvl";
    let legacy_lix_build = "nix-build-example-0";
    assert_eq!(
      retained_work_dir(&NixVariant::Nix, nix_wrapper),
      Some("build")
    );
    assert_eq!(retained_work_dir(&NixVariant::Nix, legacy_lix_build), None);
    assert_eq!(
      retained_work_dir(&NixVariant::Lix, lix_wrapper),
      cfg!(target_os = "linux").then_some("b")
    );
    assert_eq!(retained_work_dir(&NixVariant::Lix, legacy_lix_build), None);
  }

  #[test]
  fn unretained_build_is_kept() {
    use std::os::unix::fs::PermissionsExt;

    let build_root = tempfile::tempdir().expect("tempdir");
    let wrapper_path = build_root.path().join("nix-123-456");
    let work_dir = wrapper_path.join("build");
    fs::create_dir_all(&work_dir).expect("create build layout");
    fs::set_permissions(&wrapper_path, fs::Permissions::from_mode(0o755))
      .expect("make wrapper public");
    let planned_metadata =
      wrapper_path.symlink_metadata().expect("identify candidate");
    remove_build_dir_nofail(
      &RetainedBuild {
        path:     wrapper_path,
        metadata: planned_metadata,
        tbr:      true,
      },
      &NixVariant::Nix,
    );
    assert!(work_dir.is_dir());
  }

  #[test]
  fn cleaning_rolled_back_profile_requires_opt_in_to_delete_selected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("profile");
    for number in 1..=3 {
      let target = dir.path().join(format!("contents-{number}"));
      fs::create_dir(&target).expect("contents");
      symlink(&target, dir.path().join(format!("profile-{number}-link")))
        .expect("generation");
    }
    symlink("profile-1-link", &profile).expect("profile");

    let keep_since = humantime::Duration::from(Duration::ZERO);
    let generations = cleanable_generations(&profile, 1, keep_since, false)
      .expect("cleanable generations");
    let tagged = |generations: &GenerationsTagged, number| {
      generations
        .iter()
        .find(|(generation, _)| generation.number == number)
        .map(|(_, remove)| *remove)
    };
    assert_eq!(tagged(&generations, 1), Some(false));
    assert_eq!(tagged(&generations, 2), Some(true));
    assert_eq!(tagged(&generations, 3), Some(false));

    let opted_in = cleanable_generations(&profile, 1, keep_since, true)
      .expect("opt-in cleanable generations");
    assert_eq!(tagged(&opted_in, 1), Some(true));
    assert_eq!(tagged(&opted_in, 2), Some(true));
    assert_eq!(tagged(&opted_in, 3), Some(false));
  }

  #[test]
  fn selected_generation_switched_after_tagging_is_not_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let profile = dir.path().join("profile");
    for number in 1..=3 {
      let target = dir.path().join(format!("contents-{number}"));
      fs::create_dir(&target).expect("contents");
      symlink(&target, dir.path().join(format!("profile-{number}-link")))
        .expect("generation");
    }
    symlink("profile-1-link", &profile).expect("profile");

    let generations = cleanable_generations(
      &profile,
      0,
      humantime::Duration::from(Duration::ZERO),
      false,
    )
    .expect("cleanable generations");
    fs::remove_file(&profile).expect("remove old profile link");
    symlink("profile-2-link", &profile).expect("switch profile");

    remove_tagged_generations(&profile, &generations, false)
      .expect("remove old generations");
    assert_eq!(
      profile.read_link().expect("selected generation"),
      Path::new("profile-2-link")
    );
    assert!(profile.exists(), "selected generation must remain live");
    assert!(!dir.path().join("profile-3-link").exists());
  }

  #[test]
  fn store_direct_child_accepts_top_level_entry() {
    assert!(is_nix_store_direct_child(Path::new(
      "/nix/store/abc123zzz-foo-1.0"
    )));
  }

  #[test]
  fn store_direct_child_rejects_nested_path() {
    assert!(!is_nix_store_direct_child(Path::new(
      "/nix/store/abc123zzz-foo-1.0/bin/foo"
    )));
  }

  #[test]
  fn store_direct_child_rejects_store_root_itself() {
    assert!(!is_nix_store_direct_child(Path::new("/nix/store")));
  }

  #[test]
  fn store_direct_child_rejects_unrelated_paths() {
    assert!(!is_nix_store_direct_child(Path::new("/home/user/result")));
    assert!(!is_nix_store_direct_child(Path::new("/result")));
    assert!(!is_nix_store_direct_child(Path::new(
      "/nix/store-backup/abc"
    )));
  }

  #[test]
  fn direnv_regex_matches_dotdirenv_subpath() {
    assert!(DIRENV_REGEX.is_match("/home/user/project/.direnv/python3.11"));
  }

  #[test]
  fn direnv_regex_matches_layouts_subpath() {
    assert!(
      DIRENV_REGEX.is_match("/home/user/project/direnv/layouts/python3.11")
    );
  }

  #[test]
  fn direnv_regex_rejects_result_and_store_paths() {
    assert!(!DIRENV_REGEX.is_match("/home/user/project/result"));
    assert!(!DIRENV_REGEX.is_match("/nix/store/abc123zzz-foo-1.0"));
  }

  #[test]
  fn gcroot_filter_passes_direnv_path() {
    let src = Path::new("/nix/var/nix/gcroots/project-direnv");
    let dst = Path::new("/home/user/project/.direnv/something");
    let regexes = [&*DIRENV_REGEX];
    assert!(gcroot_matches_filter(src, dst, &regexes));
  }

  #[test]
  fn gcroot_filter_rejects_auto_store_direct_child_without_result_name() {
    // A direct-store-child target that isn't reached through a
    // `result`-shaped path (e.g., a raw store path registered as an
    // indirect root) is not eligible for age-based cleanup.
    let src = Path::new("/nix/var/nix/gcroots/auto/example");
    let dst = Path::new("/nix/store/abc123zzz-foo-1.0");
    let regexes = [&*DIRENV_REGEX];
    assert!(!gcroot_matches_filter(src, dst, &regexes));
  }

  #[test]
  fn gcroot_filter_rejects_current_home_shaped_auto_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let link = dir.path().join("current-home");
    std::os::unix::fs::symlink("/nix/store/abc123zzz-foo-1.0", &link)
      .expect("symlink");

    let src = Path::new("/nix/var/nix/gcroots/auto/example");
    let regexes = [&*DIRENV_REGEX];
    assert!(
      !gcroot_matches_filter(src, &link, &regexes),
      "current-home-shaped roots must not be subject to age-based cleanup"
    );
  }

  #[test]
  fn build_result_link_matches_result_and_variants() {
    assert!(is_build_result_link(Path::new("/home/user/project/result")));
    assert!(is_build_result_link(Path::new(
      "/home/user/project/result-dev"
    )));
    assert!(is_build_result_link(Path::new(
      "/home/user/project/result-bin"
    )));
  }

  #[test]
  fn build_result_link_rejects_current_home_and_system() {
    assert!(!is_build_result_link(Path::new(
      "/var/lib/foo/current-home"
    )));
    assert!(!is_build_result_link(Path::new("/run/current-system")));
    assert!(!is_build_result_link(Path::new(
      "/nix/store/abc123zzz-foo-1.0"
    )));
  }

  #[test]
  fn gcroot_filter_rejects_non_auto_store_direct_child() {
    let src = Path::new("/nix/var/nix/gcroots/current-system");
    let dst = Path::new("/nix/store/abc123zzz-foo-1.0");
    let regexes = [&*DIRENV_REGEX];
    assert!(!gcroot_matches_filter(src, dst, &regexes));
  }

  #[test]
  fn gcroot_filter_passes_auto_symlink_to_store_direct_child() {
    let dir = tempfile::tempdir().expect("tempdir");
    let link = dir.path().join("result");
    std::os::unix::fs::symlink("/nix/store/abc123zzz-foo-1.0", &link)
      .expect("symlink");

    let src = Path::new("/nix/var/nix/gcroots/auto/example");
    let regexes = [&*DIRENV_REGEX];
    assert!(gcroot_matches_filter(src, &link, &regexes));
  }

  #[test]
  fn direct_store_filter_is_limited_to_auto_gcroots() {
    assert!(is_auto_gcroot_entry(Path::new(
      "/nix/var/nix/gcroots/auto/example"
    )));
    assert!(!is_auto_gcroot_entry(Path::new(
      "/nix/var/nix/gcroots/current-system"
    )));
    assert!(!is_auto_gcroot_entry(Path::new(
      "/nix/var/nix/gcroots/booted-system"
    )));
    assert!(!is_auto_gcroot_entry(Path::new(
      "/nix/var/nix/gcroots/profiles/system"
    )));
  }

  #[test]
  fn gcroot_cleanup_removes_source_not_system_destination() {
    let gcroot = GcRootTagged {
      src: PathBuf::from("/nix/var/nix/gcroots/auto/example"),
      dst: PathBuf::from("/run/current-system"),
      tbr: true,
    };

    assert_eq!(
      gcroot_path_to_remove(&gcroot),
      Path::new("/nix/var/nix/gcroots/auto/example")
    );
    assert_ne!(gcroot_path_to_remove(&gcroot), gcroot.dst.as_path());
  }

  #[test]
  fn gcroot_cleanup_removes_source_not_profile_destination() {
    let gcroot = GcRootTagged {
      src: PathBuf::from("/nix/var/nix/gcroots/auto/example"),
      dst: PathBuf::from("/nix/var/nix/profiles/system-2-link"),
      tbr: true,
    };

    assert_eq!(
      gcroot_path_to_remove(&gcroot),
      Path::new("/nix/var/nix/gcroots/auto/example")
    );
    assert_ne!(gcroot_path_to_remove(&gcroot), gcroot.dst.as_path());
  }

  #[test]
  fn gcroot_filter_rejects_arbitrary_path() {
    let src = Path::new("/nix/var/nix/gcroots/auto/example");
    let dst = Path::new("/home/user/some-random-link");
    let regexes = [&*DIRENV_REGEX];
    assert!(!gcroot_matches_filter(src, dst, &regexes));
  }

  #[test]
  fn missing_path_triggers_case_a_condition() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gone = dir.path().join("gone");
    assert!(!gone.is_symlink() && !gone.exists());
  }

  #[test]
  fn broken_symlink_does_not_trigger_case_a() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("gone");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");
    assert!(link.is_symlink());
    assert!(!link.exists());
    assert!(link.is_symlink() || link.exists());
  }

  #[test]
  fn broken_symlink_metadata_fails() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("gone");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    assert!(link.is_symlink(), "symlink should exist");
    assert!(
      link.metadata().is_err(),
      "following broken symlink should fail"
    );
  }

  #[test]
  fn orphaned_current_home_shaped_root_is_still_removable() {
    // Even though a current-home-shaped root is exempt from age-based cleanup
    // (also see: gcroot_filter_rejects_current_home_shaped_auto_root), once
    // its target is actually gone it must still be detected as
    // broken. This is sorta universal, and filter independent.
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("gone-home");
    let link = dir.path().join("current-home");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    assert!(!is_build_result_link(&link));
    assert!(
      link.metadata().is_err(),
      "broken current-home-shaped symlink must be detected as orphaned \
       regardless of its name"
    );
  }

  #[test]
  fn live_symlink_metadata_succeeds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("real");
    std::fs::write(&target, b"").expect("write");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    assert!(link.is_symlink(), "symlink should exist");
    assert!(
      link.metadata().is_ok(),
      "live symlink metadata should succeed"
    );
  }
}
