//! Shared types: the job spec, its validation, the Nix generator, and the wire protocol.

mod protocol;
mod render;
mod spec;
mod validate;

pub use protocol::{
    BuildFailure, BuildOutcome, BuildSuccess, ClosureEntry, DispatcherToWorker, JobId, JobState,
    PROTOCOL_VERSION, Secret, WorkerId, WorkerInfo, WorkerToDispatcher, check_protocol_version,
};
pub use render::{RenderedJob, render};
pub use spec::{JobSpec, NixpkgsPin, SCHEMA_VERSION, Source};
pub use validate::{
    MAX_ENV_VALUE_BYTES, MAX_ENV_VARS, MAX_NAME_LEN, MAX_PACKAGES, MAX_SCRIPT_BYTES, MAX_URL_LEN,
    check_https_url,
};

#[cfg(test)]
pub(crate) mod testutil {
    use crate::spec::JobSpec;

    pub fn hello() -> JobSpec {
        JobSpec::from_yaml(include_str!("../../../examples/hello-c/job.yaml")).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::hello;

    #[test]
    fn parses_hello_c() {
        let spec = hello();
        assert_eq!(spec.name, "hello-c");
        assert_eq!(spec.schema_version, 1);
        assert_eq!(spec.native_build_inputs, vec!["gnumake"]);
        assert!(spec.build_inputs.is_empty() && spec.env.is_empty());
        assert!(matches!(spec.src, Source::Git { .. }));
    }

    #[test]
    fn yaml_roundtrip_keeps_multiline_scripts() {
        let mut s = hello();
        s.configure = "patchShebangs .\n./configure --prefix=\"$PREFIX\"\n".into();
        s.env.insert("CFLAGS".into(), "-O2".into());
        let back = JobSpec::from_yaml(&s.to_yaml().unwrap()).unwrap();
        assert_eq!(back.configure, s.configure);
        assert_eq!(back.build, s.build);
        assert_eq!(back.env, s.env);
        back.validate().unwrap();
    }

    #[test]
    fn https_url_check_is_public() {
        check_https_url("https://github.com/a/b").unwrap();
        assert!(check_https_url("file:///x").is_err());
    }

    #[test]
    fn rejects_unknown_and_missing_fields() {
        let base = include_str!("../../../examples/hello-c/job.yaml");
        let typo = base.replace("native_build_inputs:", "native_build_input:");
        assert!(JobSpec::from_yaml(&typo).is_err());
        assert!(JobSpec::from_yaml(&format!("{base}bogus: 1\n")).is_err());
        let missing = base.replace("name: hello-c\n", "");
        assert!(JobSpec::from_yaml(&missing).is_err());
    }

    #[test]
    fn optional_fields_default() {
        let minimal =
            include_str!("../../../examples/hello-c/job.yaml").replace("schema_version: 1\n", "");
        let s = JobSpec::from_yaml(&minimal).unwrap();
        assert_eq!(s.schema_version, SCHEMA_VERSION);
        assert!(s.configure.is_empty() && s.check.is_empty());
    }
}
