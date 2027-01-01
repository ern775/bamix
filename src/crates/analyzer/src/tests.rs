use std::fs;

use super::*;

fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    for (name, body) in files {
        let p = t.path().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    t
}

fn analyze(files: &[(&str, &str)]) -> Result<Analysis> {
    let t = repo(files);
    analyze_dir(t.path())
}

#[test]
fn makefile_with_prefix_and_install() {
    let a = analyze(&[("Makefile", "PREFIX ?= /usr/local\nall:\n\tcc -o app main.c\ninstall: all\n\tinstall app $(PREFIX)/bin\n")]).unwrap();
    assert_eq!(a.provider, "makefile");
    assert!(a.plan.build.contains("make -j\"${NIX_BUILD_CORES:-1}\""));
    assert_eq!(a.plan.install, "make install PREFIX=\"$PREFIX\"\n");
    assert!(a.plan.native_build_inputs.is_empty());
    assert!(a.notes.is_empty(), "{:?}", a.notes);
}

#[test]
fn makefile_lowercase_prefix_and_lua_style_install_top() {
    let a = analyze(&[(
        "Makefile",
        "prefix = /usr\nINSTALL_TOP= /usr/local\ninstall:\n\ttrue\n",
    )])
    .unwrap();
    assert_eq!(
        a.plan.install,
        "make install PREFIX=\"$PREFIX\" prefix=\"$PREFIX\" INSTALL_TOP=\"$PREFIX\"\n"
    );
}

#[test]
fn makefile_install_without_known_variable_adds_note() {
    let a = analyze(&[("Makefile", "install:\n\tcp x /usr/bin\n")]).unwrap();
    assert!(
        a.notes
            .iter()
            .any(|n| n.contains("does not mention PREFIX"))
    );
}

#[test]
fn makefile_without_install_copies_executables() {
    let a = analyze(&[("Makefile", "all:\n\tcc -o kilo kilo.c\n")]).unwrap();
    assert!(
        a.plan
            .install
            .contains("find . -maxdepth 1 -type f -perm -u+x")
    );
    assert!(a.notes.iter().any(|n| n.contains("no install target")));
}

#[test]
fn makefile_target_detection_ignores_variables_and_phony() {
    let a = analyze(&[(
        "Makefile",
        ".PHONY: install\ninstall_dir := /x\nall:\n\ttrue\n",
    )])
    .unwrap();
    assert!(a.notes.iter().any(|n| n.contains("no install target")));
}

#[test]
fn cmake_plan_and_hints() {
    let a = analyze(&[(
        "CMakeLists.txt",
        "find_package(ZLIB REQUIRED)\nfind_package(OpenSSL)\n",
    )])
    .unwrap();
    assert_eq!(a.provider, "cmake");
    assert_eq!(a.plan.native_build_inputs, vec!["cmake"]);
    assert!(
        a.plan
            .configure
            .contains("-DCMAKE_INSTALL_PREFIX=\"$PREFIX\"")
    );
    assert!(a.plan.configure.contains("bamix-build"));
    let attrs: Vec<&str> = a.hints.iter().map(|h| h.attr.as_str()).collect();
    assert_eq!(attrs, vec!["zlib", "openssl"]);
    assert!(
        a.plan.build_inputs.is_empty(),
        "hints are suggestions, not applied"
    );
}

#[test]
fn meson_plan() {
    let a = analyze(&[("meson.build", "project('x', 'c')\n")]).unwrap();
    assert_eq!(a.provider, "meson");
    assert_eq!(a.plan.native_build_inputs, vec!["meson", "ninja"]);
    assert!(a.plan.install.starts_with("meson install"));
}

#[test]
fn autotools_with_and_without_generated_configure() {
    let a = analyze(&[("configure", "#!/bin/sh\n"), ("Makefile.in", "")]).unwrap();
    assert_eq!(a.provider, "autotools");
    assert!(a.plan.native_build_inputs.is_empty());
    assert!(
        a.plan
            .configure
            .contains("./configure --prefix=\"$PREFIX\"")
    );
    assert!(!a.plan.configure.contains("autoreconf"));

    let b = analyze(&[("configure.ac", "PKG_PROG_PKG_CONFIG\n")]).unwrap();
    assert!(b.plan.configure.contains("autoreconf -fi"));
    assert!(b.plan.native_build_inputs.contains(&"autoconf".to_string()));
    assert!(
        b.hints.iter().all(|h| h.attr != "pkg-config"),
        "already in the plan"
    );
    assert!(b.notes.iter().any(|n| n.contains("autoreconf")));
}

#[test]
fn priority_and_ambiguity_note() {
    let a = analyze(&[("CMakeLists.txt", ""), ("Makefile", "install:\n")]).unwrap();
    assert_eq!(a.provider, "cmake");
    assert!(
        a.notes
            .iter()
            .any(|n| n.contains("also found markers for: makefile"))
    );
}

#[test]
fn unsupported_ecosystems_fail_with_a_way_forward() {
    for (marker, word) in [("package.json", "node"), ("pyproject.toml", "python")] {
        let err = analyze(&[(marker, ""), ("Makefile", "all:\n")])
            .unwrap_err()
            .to_string();
        assert!(err.contains(word) && err.contains("bamix.yaml"), "{err}");
    }
}

#[test]
fn nothing_detected_is_a_clear_error() {
    let err = analyze(&[("README.md", "hi")]).unwrap_err().to_string();
    assert!(
        err.contains("no supported build system") && err.contains("--build"),
        "{err}"
    );
}

#[test]
fn bamix_yaml_override_wins() {
    let a = analyze(&[
        ("CMakeLists.txt", ""),
        (
            "bamix.yaml",
            "native_build_inputs: [scons]\nbuild: scons\ninstall: scons install\n",
        ),
    ])
    .unwrap();
    assert_eq!(a.provider, "bamix.yaml");
    assert_eq!(a.plan.native_build_inputs, vec!["scons"]);
    assert_eq!(a.plan.build, "scons");
}

#[test]
fn bad_bamix_yaml_is_rejected() {
    assert!(analyze(&[("bamix.yaml", "bogus: 1\nbuild: x\n")]).is_err());
    assert!(
        analyze(&[("bamix.yaml", "native_build_inputs: [x]\n")]).is_err(),
        "must build or install something"
    );
}

#[cfg(unix)]
#[test]
fn unusable_bamix_yaml_is_an_error_not_a_silent_skip() {
    let t = repo(&[("CMakeLists.txt", "")]);
    let real = t.path().join("elsewhere.yaml");
    fs::write(&real, "build: x\ninstall: y\n").unwrap();
    std::os::unix::fs::symlink(&real, t.path().join("bamix.yaml")).unwrap();
    let err = analyze_dir(t.path()).unwrap_err().to_string();
    assert!(
        err.contains("bamix.yaml") && err.contains("symlink"),
        "{err}"
    );

    let big = repo(&[
        ("CMakeLists.txt", ""),
        ("bamix.yaml", &"# x\n".repeat(200_000)),
    ]);
    let err = analyze_dir(big.path()).unwrap_err().to_string();
    assert!(err.contains("larger than"), "{err}");

    let dir = repo(&[("CMakeLists.txt", "")]);
    fs::create_dir(dir.path().join("bamix.yaml")).unwrap();
    assert!(
        analyze_dir(dir.path())
            .unwrap_err()
            .to_string()
            .contains("not a regular file")
    );
}

#[cfg(unix)]
#[test]
fn symlinked_build_files_are_not_followed() {
    let t = tempfile::tempdir().unwrap();
    let secret = t.path().join("outside.txt");
    fs::write(&secret, "install:\nPREFIX=1\n").unwrap();
    let repo = t.path().join("repo");
    fs::create_dir(&repo).unwrap();
    std::os::unix::fs::symlink(&secret, repo.join("Makefile")).unwrap();
    let err = analyze_dir(&repo).unwrap_err().to_string();
    assert!(err.contains("no supported build system"), "{err}");
}

fn fetched(analysis: std::result::Result<Analysis, String>) -> Fetched {
    Fetched {
        url: "https://github.com/lz4/lz4".into(),
        rev: "94171b0442a9ae8f1b9bfde58d05abcb377fbcbf".into(),
        hash: "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=".into(),
        analysis,
        cargo_git_hashes: BTreeMap::new(),
        python_wheels: vec![],
        node_packages: vec![],
        node_dev_packages: vec![],
        notes: vec![],
    }
}

fn cmake_analysis() -> std::result::Result<Analysis, String> {
    analyze(&[(
        "CMakeLists.txt",
        "find_package(ZLIB)\npkg_check_modules(X x)\n",
    )])
    .map_err(|e| e.to_string())
}

#[test]
fn spec_from_detection_validates_and_roundtrips() {
    let spec = build_spec(&fetched(cmake_analysis()), &SpecOptions::default()).unwrap();
    assert_eq!(spec.name, "lz4");
    assert_eq!(spec.native_build_inputs, vec!["cmake"]);
    assert!(spec.build_inputs.is_empty());
    assert_eq!(spec.nixpkgs.as_ref().unwrap().rev, DEFAULT_NIXPKGS_REV);
    JobSpec::from_yaml(&spec.to_yaml().unwrap())
        .unwrap()
        .validate()
        .unwrap();
}

#[test]
fn accept_hints_and_extras_merge_without_duplicates() {
    let opts = SpecOptions {
        accept_hints: true,
        extra_libs: vec!["zlib".into(), "openssl".into()],
        extra_native: vec!["cmake".into(), "ninja".into()],
        ..SpecOptions::default()
    };
    let spec = build_spec(&fetched(cmake_analysis()), &opts).unwrap();
    assert_eq!(
        spec.native_build_inputs,
        vec!["cmake", "pkg-config", "ninja"]
    );
    assert_eq!(spec.build_inputs, vec!["zlib", "openssl"]);
}

#[test]
fn overrides_replace_plan_fields_and_env_is_added() {
    let opts = SpecOptions {
        build: Some("make all".into()),
        install: Some("make install DESTDIR=$out".into()),
        env: BTreeMap::from([("CFLAGS".to_string(), "-O2".to_string())]),
        name: Some("custom".into()),
        ..SpecOptions::default()
    };
    let spec = build_spec(&fetched(cmake_analysis()), &opts).unwrap();
    assert_eq!(spec.name, "custom");
    assert_eq!(spec.build, "make all");
    assert_eq!(spec.env["CFLAGS"], "-O2");
}

#[test]
fn failed_detection_is_rescued_only_by_both_manual_steps() {
    let failed = || fetched(Err("no supported build system found".into()));
    assert!(build_spec(&failed(), &SpecOptions::default()).is_err());
    let only_build = SpecOptions {
        build: Some("true".into()),
        ..SpecOptions::default()
    };
    assert!(build_spec(&failed(), &only_build).is_err());
    let both = SpecOptions {
        build: Some("cc -o app main.c".into()),
        install: Some("install -D app $out/bin/app".into()),
        ..SpecOptions::default()
    };
    assert_eq!(
        build_spec(&failed(), &both).unwrap().build,
        "cc -o app main.c"
    );
}

#[test]
fn bad_inputs_are_rejected_by_validation() {
    let opts = SpecOptions {
        extra_libs: vec!["foo; rm -rf /".into()],
        ..SpecOptions::default()
    };
    assert!(build_spec(&fetched(cmake_analysis()), &opts).is_err());
}

#[test]
fn analyze_url_requires_https() {
    let err = analyze_url(
        &FetchOptions::default(),
        "git@github.com:a/b.git",
        None,
        &SpecOptions::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("https://"));
}

#[test]
fn cargo_plan_vendors_from_the_lock_file() {
    let a = analyze(&[
        ("Cargo.toml", ""),
        ("Cargo.lock", "[[package]]\nname = \"openssl-sys\"\n"),
        ("Makefile", "all:\n"),
    ])
    .unwrap();
    assert_eq!(a.provider, "cargo");
    assert!(a.plan.cargo_vendor);
    assert!(
        a.plan
            .native_build_inputs
            .contains(&"rustPlatform.cargoSetupHook".to_string())
    );
    assert!(a.hints.iter().any(|h| h.attr == "openssl"));
}

#[test]
fn go_plan_vendors_only_what_has_to_be_fetched() {
    let required = "module a\n\nrequire (\n\texample.com/b v1.0.0\n)\n";
    let a = analyze(&[("go.mod", required), ("Makefile", "all:\n")]).unwrap();
    assert_eq!(a.provider, "go");
    assert!(a.plan.go_vendor);
    assert!(a.plan.build.contains("cp -r \"$goModules\" vendor"));
    let spec = build_spec(&fetched(Ok(a)), &SpecOptions::default()).unwrap();
    assert!(spec.go_vendor_hash.is_some());

    for files in [
        vec![("go.mod", "module a\n")],
        vec![("go.mod", required), ("vendor/modules.txt", "")],
    ] {
        let a = analyze(&files).unwrap();
        assert!(!a.plan.go_vendor, "{files:?}");
        assert!(!a.plan.build.contains("goModules"), "{files:?}");
    }

    assert!(analyze(&[("go.mod", required), ("go.work", "")]).is_err());
}

#[test]
fn python_plan_takes_the_build_backend_from_pyproject() {
    let toml = "[build-system]\nrequires = [\"Flit_Core >=3.2,<4\"]\n[project]\nname = \"a\"\n";
    let a = analyze(&[("pyproject.toml", toml), ("Makefile", "all:\n")]).unwrap();
    assert_eq!(a.provider, "python");
    assert!(
        a.plan
            .native_build_inputs
            .contains(&"python3Packages.flit-core".to_string())
    );
    build_spec(&fetched(Ok(a)), &SpecOptions::default()).unwrap();

    let a = analyze(&[("pyproject.toml", "[project]\nname = \"a\"\n")]).unwrap();
    assert!(
        a.plan
            .native_build_inputs
            .contains(&"python3Packages.setuptools".to_string())
    );
}

#[test]
fn python_dependencies_come_from_the_lock_file() {
    let toml = "[project]\ndependencies = [\"click\"]\n";
    let a = analyze(&[("pyproject.toml", toml), ("uv.lock", "")]).unwrap();
    assert!(a.plan.python_vendor);
    assert!(a.plan.install.contains("$pythonWheels"));

    let mut f = fetched(Ok(a));
    f.python_wheels = vec![common::Wheel {
        url: "https://example.com/click-8.0-py3-none-any.whl".into(),
        sha256: "a".repeat(64),
    }];
    let spec = build_spec(&f, &SpecOptions::default()).unwrap();
    assert_eq!(spec.python_wheels, f.python_wheels);
    assert!(spec.build_inputs.is_empty());

    f.python_wheels[0].url =
        "https://example.com/a-1.0-cp313-cp313-manylinux_2_17_x86_64.whl".into();
    let spec = build_spec(&f, &SpecOptions::default()).unwrap();
    assert!(
        spec.native_build_inputs
            .contains(&"autoPatchelfHook".to_string())
    );
    assert_eq!(spec.build_inputs, ["stdenv.cc.cc.lib", "zlib"]);
}

#[test]
fn python_projects_that_need_more_are_refused() {
    for (toml, why) in [
        ("[tool.poetry]\n", "no [project] table"),
        ("[project]\ndependencies = [\"click\"]\n", "uv.lock"),
        ("[project]\ndynamic = [\"dependencies\"]\n", "uv.lock"),
        (
            "[build-system]\nrequires = [\"setuptools-scm\"]\n[project]\n",
            "setuptools-scm",
        ),
    ] {
        let err = analyze(&[("pyproject.toml", toml)])
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{err}");
    }
    assert!(analyze(&[("setup.py", "")]).is_err());
}

#[test]
fn cargo_needs_a_lock_file() {
    let missing = analyze(&[("Cargo.toml", "")]).unwrap_err();
    assert!(missing.to_string().contains("without a Cargo.lock"));
}

/// Commits `files` to a new repository and returns it with its URL and commit.
fn origin(files: &[(&str, &str)]) -> (tempfile::TempDir, String, String) {
    let t = repo(files);
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(t.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "one"]);
    let rev = git(&["rev-parse", "HEAD"]);
    let url = format!("file://{}", t.path().display());
    (t, url, rev)
}

fn fetch_project_depending_on(dependency: &[(&str, &str)]) -> Fetched {
    let (_dep, dep_url, dep_rev) = origin(dependency);
    let lock = format!(
        "[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\nsource = \"git+{dep_url}#{dep_rev}\"\n"
    );
    let (_project, url, _) = origin(&[("Cargo.toml", ""), ("Cargo.lock", &lock)]);
    let opts = FetchOptions {
        allow_local: true,
        ..FetchOptions::default()
    };
    fetch_and_analyze(&opts, &url, None).unwrap()
}

fn have_nix() -> bool {
    std::process::Command::new("nix")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn git_dependencies_are_hashed_when_fetching() {
    if !have_nix() {
        eprintln!("skipped: nix not installed");
        return;
    }
    let fetched = fetch_project_depending_on(&[("Cargo.toml", "")]);
    fetched.analysis.unwrap();
    let hash = &fetched.cargo_git_hashes["dep-0.1.0"];
    assert!(hash.starts_with("sha256-"), "{hash}");

    let submodules = fetch_project_depending_on(&[(".gitmodules", "")]);
    let why = submodules.analysis.unwrap_err();
    assert!(
        why.contains("dep-0.1.0") && why.contains("submodules"),
        "{why}"
    );
}

#[test]
fn project_nix_files_come_before_every_build_system() {
    let detected = |files: &[&str]| {
        let t = tempfile::tempdir().unwrap();
        for name in files {
            std::fs::write(t.path().join(name), "").unwrap();
        }
        analyze_dir(t.path()).unwrap().provider
    };
    let all = ["flake.nix", "default.nix", "Cargo.toml", "Makefile"];
    assert_eq!(detected(&all), "flake.nix");
    assert_eq!(detected(&all[1..]), "default.nix");
    assert_eq!(detected(&["flake.nix"]), "flake.nix");
}

#[test]
fn project_nix_spec_is_replaced_only_by_both_steps() {
    let t = tempfile::tempdir().unwrap();
    std::fs::write(t.path().join("flake.nix"), "").unwrap();
    let fetched = Fetched {
        url: "https://example.com/a".into(),
        rev: "0".repeat(40),
        hash: "sha256-S9W/Quh7StBSLx7ofSaGPcOCOSoqHdm/bGnfEHAE/bk=".into(),
        analysis: analyze_dir(t.path()).map_err(|e| e.to_string()),
        cargo_git_hashes: Default::default(),
        python_wheels: vec![],
        node_packages: vec![],
        node_dev_packages: vec![],
        notes: vec![],
    };
    let spec = build_spec(&fetched, &SpecOptions::default()).unwrap();
    assert_eq!(spec.project_nix, Some(ProjectNix::Flake));
    assert!(spec.nixpkgs.is_none() && spec.build.is_empty());

    let mut opts = SpecOptions {
        build: Some("make".into()),
        ..SpecOptions::default()
    };
    assert!(build_spec(&fetched, &opts).is_err());
    opts.install = Some("make install".into());
    let spec = build_spec(&fetched, &opts).unwrap();
    assert!(spec.project_nix.is_none() && spec.nixpkgs.is_some());
}

#[test]
fn node_plan_needs_a_program_and_no_packages() {
    let ok = r#"{"bin":{"a":"a.js"},"devDependencies":{"tap":"1"},"scripts":{"test":"tap"}}"#;
    let a = analyze(&[("package.json", ok), ("Makefile", "all:\n")]).unwrap();
    assert_eq!(a.provider, "node");
    assert_eq!(a.plan.native_build_inputs, vec!["nodejs"]);

    for (package, why) in [
        (
            r#"{"bin":"a.js","dependencies":{"b":"1"}}"#,
            "package-lock.json",
        ),
        (
            r#"{"bin":"a.js","devDependencies":{"b":"1"},"scripts":{"build":"b"}}"#,
            "package-lock.json",
        ),
        (r#"{"bin":"a.js","workspaces":["p/*"]}"#, "workspaces"),
        (r#"{"name":"a"}"#, "no program"),
    ] {
        let err = analyze(&[("package.json", package)])
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn node_dependencies_are_vendored_from_the_lock_file() {
    let package = r#"{"bin":"a.js","dependencies":{"b":"1"}}"#;
    let a = analyze(&[("package.json", package), ("package-lock.json", "{}")]).unwrap();
    assert!(a.plan.node_vendor);
    assert!(a.plan.build.contains("${nodePackages:-}"));
    assert!(a.plan.build.contains("--delay-directory-restore"));
    assert!(a.plan.install.contains("cp -R node_modules"));

    let a = analyze(&[("package.json", r#"{"bin":"a.js"}"#)]).unwrap();
    assert!(!a.plan.node_vendor);
    assert!(!a.plan.build.contains("nodePackages"));

    let package = r#"{"bin":"a.js","devDependencies":{"b":"1"},"scripts":{"build":"b"}}"#;
    let a = analyze(&[("package.json", package), ("package-lock.json", "{}")]).unwrap();
    assert!(a.plan.node_vendor);
    assert!(a.plan.build.contains("${nodeDevPackages:-}"));
}

#[test]
fn node_production_build_script_is_preferred() {
    let package =
        r#"{"bin":"a.js","devDependencies":{"b":"1"},"scripts":{"build":"b","build:prod":"b -p"}}"#;
    let a = analyze(&[("package.json", package), ("package-lock.json", "{}")]).unwrap();
    assert!(a.plan.build.contains("npm run build:prod\n"));
    assert!(!a.plan.build.contains("npm run build\n"));

    let package = r#"{"bin":"a.js","devDependencies":{"b":"1"},"scripts":{"build:prod":"b"}}"#;
    let a = analyze(&[("package.json", package), ("package-lock.json", "{}")]).unwrap();
    assert!(a.plan.build.contains("npm run build:prod\n"));
    assert!(a.plan.build.contains("${nodeDevPackages:-}"));
}

#[test]
fn node_angular_builds_without_progress() {
    let package = r#"{"bin":"a.js","devDependencies":{"@angular/cli":"21"},"scripts":{"build:prod":"ng build"}}"#;
    let a = analyze(&[("package.json", package), ("package-lock.json", "{}")]).unwrap();
    assert!(
        a.plan
            .build
            .contains("npm run build:prod -- --progress=false\n")
    );

    let package = r#"{"bin":"a.js","scripts":{"build":"tsc"}}"#;
    let a = analyze(&[("package.json", package)]).unwrap();
    assert!(!a.plan.build.contains("--progress"));
}

#[test]
fn node_requirements_do_not_need_a_program() {
    let needs = crate::node::requirements(r#"{"dependencies":{"b":"1"}}"#).unwrap();
    assert!(needs.vendor && !needs.program);
}

#[test]
fn electron_apps_need_no_bin() {
    let package = r#"{"name":"a","devDependencies":{"electron":"^43.0.0"}}"#;
    let a = analyze(&[("package.json", package)]).unwrap();
    assert_eq!(a.plan.native_build_inputs, vec!["nodejs", "electron_43"]);
    assert!(a.plan.install.contains("command -v electron"));
    assert!(!a.plan.build.contains("npm pack"));

    let package = r#"{"bin":"a.js","devDependencies":{"electron":"latest"}}"#;
    let a = analyze(&[("package.json", package)]).unwrap();
    assert_eq!(a.plan.native_build_inputs, vec!["nodejs"]);
    assert!(a.plan.build.contains("npm pack"));
}
