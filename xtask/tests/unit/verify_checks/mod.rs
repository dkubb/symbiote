use std::fs;

use super::*;

mod common;
use common::{TempDir, sample_verin_lockfile, setup_composition_root_fixture};

mod architecture;
mod cfg_resolver;
mod composition_root;
mod domain_backing;
mod gherkin;
mod glossary;
mod import_resolver;
mod json_schema;
mod os_clock;
mod plan_provenance;
mod port_parity;
mod provenance;
mod skills;
mod source_hygiene;
mod test_layout;
mod verin_pin;
mod verin_verus;
mod workflows;
mod workspace;
mod xtask_docs;
