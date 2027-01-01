//! One provider per build system. Each looks at marker files in the repo root and, if it
//! matches, produces a `BuildPlan`. Scripts run inside Nix's stdenv phases, where
//! `$PREFIX` is the output path and `patchShebangs` is available.

use anyhow::{Context, Result, anyhow, bail};

use crate::files::RepoFiles;
use crate::node;
use crate::plan::BuildPlan;
use crate::python;

const JOBS: &str = "-j\"${NIX_BUILD_CORES:-1}\"";

pub struct Planned {
    pub plan: BuildPlan,
    pub notes: Vec<String>,
    /// Build files whose text is scanned for dependency hints.
    pub hint_files: Vec<&'static str>,
}

pub trait Provider {
    fn name(&self) -> &'static str;
    fn detect(&self, f: &RepoFiles) -> bool;
    fn plan(&self, f: &RepoFiles) -> Result<Planned>;
}

/// Providers in priority order. The first match wins and the others are reported in a note.
/// Ecosystems that need vendored dependencies come before Makefile, because their
/// Makefiles are usually thin wrappers around a tool that needs network access.
pub fn all() -> Vec<Box<dyn Provider>> {
    vec![
        Box::new(Meson),
        Box::new(CMake),
        Box::new(Autotools),
        Box::new(Cargo),
        Box::new(Go),
        Box::new(Node),
        Box::new(Python),
        Box::new(Makefile),
    ]
}

fn assigns_var(text: &str, name: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim_start();
        let l = l.strip_prefix("export ").map(str::trim_start).unwrap_or(l);
        let Some(rest) = l.strip_prefix(name) else {
            return false;
        };
        let rest = rest.trim_start();
        ["=", ":=", "?=", "+=", "::="]
            .iter()
            .any(|op| rest.starts_with(op))
    })
}

fn has_target(text: &str, target: &str) -> bool {
    text.lines().any(|l| {
        l.strip_prefix(target)
            .map(|rest| rest.trim_start().starts_with(':') && !rest.trim_start().starts_with(":="))
            .unwrap_or(false)
    })
}

struct Makefile;

const MAKEFILE_NAMES: [&str; 3] = ["GNUmakefile", "makefile", "Makefile"];

impl Provider for Makefile {
    fn name(&self) -> &'static str {
        "makefile"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.first_existing(&MAKEFILE_NAMES).is_some()
    }

    fn plan(&self, f: &RepoFiles) -> Result<Planned> {
        let file = f.first_existing(&MAKEFILE_NAMES).expect("detected");
        let text = f.read(file).unwrap_or_default();
        let mut notes = Vec::new();

        let install = if has_target(&text, "install") {
            let mut args = vec![r#"PREFIX="$PREFIX""#.to_string()];
            if assigns_var(&text, "prefix") {
                args.push(r#"prefix="$PREFIX""#.into());
            }
            if assigns_var(&text, "INSTALL_TOP") {
                args.push(r#"INSTALL_TOP="$PREFIX""#.into());
            }
            if !["PREFIX", "prefix", "INSTALL_TOP"]
                .iter()
                .any(|v| assigns_var(&text, v))
            {
                notes.push(format!(
                    "{file} has an install target but does not mention PREFIX/prefix/INSTALL_TOP; \
                     if files land in the wrong place, pass --install explicitly"
                ));
            }
            format!("make install {}\n", args.join(" "))
        } else {
            notes.push(format!(
                "{file} has no install target: the install step copies executable files from \
                 the top directory into $out/bin (heuristic). Use --install to override"
            ));
            "mkdir -p \"$PREFIX/bin\"\n\
             find . -maxdepth 1 -type f -perm -u+x ! -name '*.sh' -exec cp {} \"$PREFIX/bin/\" \\;\n"
                .to_string()
        };

        Ok(Planned {
            plan: BuildPlan {
                build: format!("patchShebangs .\nmake {JOBS}\n"),
                install,
                ..BuildPlan::default()
            },
            notes,
            hint_files: vec![file],
        })
    }
}

struct Autotools;

impl Provider for Autotools {
    fn name(&self) -> &'static str {
        "autotools"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("configure") || f.has("configure.ac") || f.has("configure.in")
    }

    fn plan(&self, f: &RepoFiles) -> Result<Planned> {
        let mut plan = BuildPlan {
            build: format!("make {JOBS}\n"),
            install: "make install\n".into(),
            ..BuildPlan::default()
        };
        let mut notes = Vec::new();
        if f.has("configure") {
            plan.configure = "patchShebangs .\n./configure --prefix=\"$PREFIX\"\n".into();
        } else {
            plan.native_build_inputs = ["autoconf", "automake", "libtool", "pkg-config"]
                .map(String::from)
                .to_vec();
            plan.configure =
                "patchShebangs .\nautoreconf -fi\n./configure --prefix=\"$PREFIX\"\n".into();
            notes.push("no generated `configure` script; running autoreconf first".into());
        }
        Ok(Planned {
            plan,
            notes,
            hint_files: vec!["configure.ac", "configure.in"],
        })
    }
}

struct CMake;

impl Provider for CMake {
    fn name(&self) -> &'static str {
        "cmake"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("CMakeLists.txt")
    }

    fn plan(&self, _f: &RepoFiles) -> Result<Planned> {
        // An explicit configure script keeps cmake's setup hook from running its own
        // configure phase in a different directory. `bamix-build` can't clash with a
        // `build/` directory that the repo itself ships.
        Ok(Planned {
            plan: BuildPlan {
                native_build_inputs: vec!["cmake".into()],
                configure: "patchShebangs .\n\
                            cmake -S . -B bamix-build -DCMAKE_BUILD_TYPE=Release \
                            -DCMAKE_INSTALL_PREFIX=\"$PREFIX\"\n"
                    .into(),
                build: "cmake --build bamix-build --parallel \"${NIX_BUILD_CORES:-1}\"\n".into(),
                install: "cmake --install bamix-build\n".into(),
                ..BuildPlan::default()
            },
            notes: vec![],
            hint_files: vec!["CMakeLists.txt"],
        })
    }
}

struct Meson;

impl Provider for Meson {
    fn name(&self) -> &'static str {
        "meson"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("meson.build")
    }

    fn plan(&self, _f: &RepoFiles) -> Result<Planned> {
        Ok(Planned {
            plan: BuildPlan {
                native_build_inputs: vec!["meson".into(), "ninja".into()],
                configure: "patchShebangs .\n\
                            meson setup bamix-build --prefix=\"$PREFIX\" --buildtype=release\n"
                    .into(),
                build: "meson compile -C bamix-build -j \"${NIX_BUILD_CORES:-1}\"\n".into(),
                install: "meson install -C bamix-build\n".into(),
                ..BuildPlan::default()
            },
            notes: vec![],
            hint_files: vec!["meson.build"],
        })
    }
}

struct Cargo;

impl Provider for Cargo {
    fn name(&self) -> &'static str {
        "cargo"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("Cargo.toml")
    }

    fn plan(&self, f: &RepoFiles) -> Result<Planned> {
        if f.read_override("Cargo.lock")?.is_none() {
            bail!(
                "detected a cargo project without a Cargo.lock; the crate versions and hashes \
                 come from it, so commit one to the repository"
            );
        };
        Ok(Planned {
            plan: BuildPlan {
                native_build_inputs: ["cargo", "rustc", "rustPlatform.cargoSetupHook"]
                    .map(String::from)
                    .to_vec(),
                cargo_vendor: true,
                build: "cargo build --release --locked --offline -j \"${NIX_BUILD_CORES:-1}\"\n"
                    .into(),
                // Copying, unlike `cargo install`, also works for a workspace.
                install: "mkdir -p \"$PREFIX/bin\"\n\
                          find target/release -maxdepth 1 -type f -executable ! -name '*.so' \
                          -exec cp {} \"$PREFIX/bin/\" \\;\n\
                          if [ -z \"$(ls -A \"$PREFIX/bin\")\" ]; then echo 'no program was built' >&2; exit 1; fi\n"
                    .into(),
                ..BuildPlan::default()
            },
            notes: vec![],
            hint_files: vec!["Cargo.lock"],
        })
    }
}

struct Go;

/// Whether `go.mod` names modules that have to be fetched.
fn has_requirements(go_mod: &str) -> bool {
    go_mod.lines().any(|l| {
        l.trim_start()
            .strip_prefix("require")
            .is_some_and(|rest| rest.starts_with([' ', '\t', '(']))
    })
}

impl Provider for Go {
    fn name(&self) -> &'static str {
        "go"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("go.mod")
    }

    fn plan(&self, f: &RepoFiles) -> Result<Planned> {
        if f.has("go.work") {
            bail!("detected a Go workspace (go.work), which is not supported yet");
        }
        let go_mod = f.read_override("go.mod")?.unwrap_or_default();
        // a committed vendor directory is used by go as it is
        let go_vendor = has_requirements(&go_mod) && !f.has("vendor/modules.txt");
        let (copy, flag) = if go_vendor {
            (
                "rm -rf vendor\ncp -r \"$goModules\" vendor\n",
                " -mod=vendor",
            )
        } else {
            ("", "")
        };
        Ok(Planned {
            plan: BuildPlan {
                native_build_inputs: vec!["go".into()],
                go_vendor,
                build: format!(
                    "export GOCACHE=\"$TMPDIR/go-cache\" GOPATH=\"$TMPDIR/go\" \
                     GOPROXY=off GOTOOLCHAIN=local\n\
                     {copy}go build{flag} -trimpath -p \"${{NIX_BUILD_CORES:-1}}\" \
                     -o bamix-build/ ./...\n"
                ),
                install: "mkdir -p \"$PREFIX/bin\"\ncp bamix-build/* \"$PREFIX/bin/\"\n".into(),
                ..BuildPlan::default()
            },
            notes: vec![],
            hint_files: vec![],
        })
    }
}

struct Python;

impl Provider for Python {
    fn name(&self) -> &'static str {
        "python"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("pyproject.toml") || f.has("setup.py")
    }

    fn plan(&self, f: &RepoFiles) -> Result<Planned> {
        let needs = f
            .read_override("pyproject.toml")?
            .context("there is no pyproject.toml")
            .and_then(|text| python::requirements(&text))
            .and_then(|needs| {
                if needs.has_dependencies && !f.has("uv.lock") {
                    bail!("it has dependencies but no uv.lock; run `uv lock` and commit it");
                }
                Ok(needs)
            })
            .map_err(|e| {
                anyhow!(
                    "detected a python project that cannot be built: {e:#}. Commit a \
                     `bamix.yaml` with your own build/install steps, or pass --build and --install"
                )
            })?;
        let mut native_build_inputs: Vec<String> =
            ["python3", "python3Packages.pip", "makeWrapper"]
                .map(String::from)
                .to_vec();
        native_build_inputs.extend(needs.backends);
        // `--ignore-installed`: what the build backend brought along is not part of the result
        let dependencies = if needs.has_dependencies {
            "python3 -m pip install --ignore-installed --no-index --no-cache-dir \
             --find-links=\"$pythonWheels\" --prefix=\"$PREFIX\" bamix-dist/*.whl\n"
        } else {
            ""
        };
        Ok(Planned {
            plan: BuildPlan {
                native_build_inputs,
                python_vendor: needs.has_dependencies,
                build: "python3 -m pip wheel --no-deps --no-build-isolation --no-index \
                        --no-cache-dir -w bamix-dist .\n"
                    .into(),
                // the programs have to find the modules installed next to them
                install: format!(
                    "python3 -m pip install --no-deps --no-index --no-cache-dir \
                          --prefix=\"$PREFIX\" bamix-dist/*.whl\n\
                          if [ -z \"$(ls -A \"$PREFIX/bin\" 2>/dev/null)\" ]; then echo 'no program was installed' >&2; exit 1; fi\n\
                          {dependencies}\
                          site=\"$PREFIX/$(python3 -c 'import sysconfig; print(sysconfig.get_path(\"purelib\", vars={{\"base\": \"\"}}).lstrip(\"/\"))')\"\n\
                          for program in \"$PREFIX\"/bin/*; do wrapProgram \"$program\" --prefix PYTHONPATH : \"$site\"; done\n"
                ),
                ..BuildPlan::default()
            },
            notes: vec![],
            hint_files: vec![],
        })
    }
}

struct Node;

impl Provider for Node {
    fn name(&self) -> &'static str {
        "node"
    }

    fn detect(&self, f: &RepoFiles) -> bool {
        f.has("package.json")
    }

    fn plan(&self, f: &RepoFiles) -> Result<Planned> {
        let needs = f
            .read_override("package.json")?
            .context("package.json cannot be read")
            .and_then(|text| node::requirements(&text))
            .and_then(|needs| {
                if !needs.program && needs.electron.is_none() {
                    bail!("package.json names no program (`bin`)");
                }
                if needs.vendor && !f.has("package-lock.json") {
                    bail!("it has dependencies but no package-lock.json; commit one");
                }
                Ok(needs)
            })
            .map_err(|e| {
                anyhow!(
                    "detected a node project that cannot be built: {e:#}. Commit a \
                     `bamix.yaml` with your own build/install steps, or pass --build and --install"
                )
            })?;
        // The lock file's layout is recreated by unpacking. A tarball may list directories
        // without `x`, which has to be added before anything is unpacked into them.
        let (unpack, prune, restore) = if needs.vendor {
            (
                "rm -rf node_modules npm-shrinkwrap.json\n\
                 mkdir node_modules\n\
                 for packages in \"${nodePackages:-}\" \"${nodeDevPackages:-}\"; do\n  \
                 [ -n \"$packages\" ] || continue\n  \
                 (cd \"$packages\" && find . -name '*.tgz' | LC_ALL=C sort) | while read -r f; do\n    \
                 mkdir -p \"${f%.tgz}\"\n    \
                 tar -xzf \"$packages/$f\" -C \"${f%.tgz}\" --strip-components=1 --delay-directory-restore\n    \
                 chmod -R u+rwX \"${f%.tgz}\"\n  \
                 done\n\
                 done\n\
                 npm rebuild --ignore-scripts --no-audit --no-fund\n",
                "if [ -n \"${nodeDevPackages:-}\" ]; then\n  \
                 (cd \"$nodeDevPackages\" && find . -name '*.tgz') | while read -r f; do rm -rf \"${f%.tgz}\"; done\n\
                 fi\n\
                 find node_modules -name .bin -prune -exec rm -rf {} +\n",
                "pkg=\"$PREFIX/lib/node_modules/$(node -p 'require(\"./package.json\").name')\"\n\
                 cp \"$TMPDIR/bamix-package.json\" \"$pkg/package.json\"\n\
                 cp -R node_modules \"$pkg/\"\n",
            )
        } else {
            ("", "", "")
        };
        // Nix gives the builder a terminal without a size, on which Angular's progress
        // output never finishes.
        let quiet = if needs.angular {
            " -- --progress=false"
        } else {
            ""
        };
        let run = needs
            .script
            .map(|script| format!("npm run {script}{quiet}\n"))
            .unwrap_or_default();
        let mut native_build_inputs = vec!["nodejs".to_string()];
        let (pack, install) = match needs.electron.filter(|_| !needs.program) {
            // An application is run from its own tree: `npm pack` would leave out
            // ignored files, which is where build output usually is.
            Some(electron) => {
                native_build_inputs.push(electron);
                (
                    String::new(),
                    "name=$(node -p '(require(\"./package.json\").name || \"app\").split(\"/\").pop()')\n\
                     app=\"$PREFIX/lib/$name\"\n\
                     mkdir -p \"$app\" \"$PREFIX/bin\"\n\
                     cp -R . \"$app/\"\n\
                     rm -rf \"$app/.angular\"\n\
                     patchShebangs --build \"$app\"\n\
                     printf '#!%s\\nexec %s %s \"$@\"\\n' \"$(command -v bash)\" \"$(command -v electron)\" \"$app\" > \"$PREFIX/bin/$name\"\n\
                     chmod +x \"$PREFIX/bin/$name\"\n"
                        .to_string(),
                )
            }
            // `package.json` loses its dependencies while packing, or `npm install`
            // would try to fetch them.
            None => {
                let (strip, copy) = if needs.vendor {
                    (
                        "cp package.json \"$TMPDIR/bamix-package.json\"\n\
                         npm pkg delete dependencies optionalDependencies peerDependencies \
                         devDependencies bundleDependencies bundledDependencies\n",
                        restore,
                    )
                } else {
                    ("", "")
                };
                (
                    format!(
                        "{strip}\
                         mkdir \"$TMPDIR/bamix-dist\"\n\
                         npm pack --ignore-scripts --pack-destination \"$TMPDIR/bamix-dist\"\n"
                    ),
                    // npm skips a `bin` entry whose file is missing, hence the check
                    format!(
                        "npm install --global --ignore-scripts --no-audit --no-fund \
                         --prefix=\"$PREFIX\" \"$TMPDIR\"/bamix-dist/*.tgz\n\
                         if [ -z \"$(ls -A \"$PREFIX/bin\" 2>/dev/null)\" ]; then echo 'no program was installed' >&2; exit 1; fi\n\
                         {copy}\
                         patchShebangs --build \"$PREFIX/lib/node_modules\"\n"
                    ),
                )
            }
        };
        Ok(Planned {
            plan: BuildPlan {
                native_build_inputs,
                node_vendor: needs.vendor,
                build: format!(
                    "export npm_config_cache=\"$TMPDIR/npm-cache\" npm_config_offline=true \
                     npm_config_update_notifier=false\n\
                     {unpack}\
                     patchShebangs --build .\n\
                     {run}\
                     {prune}\
                     {pack}"
                ),
                install,
                ..BuildPlan::default()
            },
            notes: vec![],
            hint_files: vec![],
        })
    }
}
