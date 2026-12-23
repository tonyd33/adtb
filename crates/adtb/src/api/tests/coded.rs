use crate::catalog::testing::{Sampled, read_back, types_by_handle};
use crate::catalog::{
    Coded, ComputedRow, ConstraintRow, ConstructorRow, CtorStateRow, DefaultRow, FieldRow,
    FunctionRow, IndexCtorRow, IndexRow, MigrationOpRow, MigrationRow, NamedSetRow, OpClauseRow,
    RelationRow, RoleGrant, RoleRow, SetMemberRow, SettingRow, TypeRow, ValueStateRow, coded,
};

use super::super::bundle::{Registered, Row};
use super::super::dump::{FeedMemberRow, FeedRow};
use super::super::server::{CredentialRow, DecoyRow, PeerRow, RequestRow};
use super::super::verify::FindingRow;
use crate::catalog::AuditRow;

/// A check run over one codec's row type, returning each way it fails.
trait Check {
    fn run<T: Sampled>(&self) -> Vec<String>;
}

/// Returns each way `check` fails over the codec of `c`.
fn each(c: Coded, check: &impl Check) -> Vec<String> {
    fn of<T: Sampled>(c: Coded, check: &impl Check) -> Vec<String> {
        assert_eq!(c, coded::<T>());
        check.run::<T>()
    }
    match c {
        Coded::Roles => of::<RoleRow>(c, check),
        Coded::Grants => of::<RoleGrant>(c, check),
        Coded::Migrations => of::<MigrationRow>(c, check),
        Coded::Settings => of::<SettingRow>(c, check),
        Coded::Bundles => of::<Row>(c, check),
        Coded::Registered => of::<Registered>(c, check),
        Coded::Feeds => of::<FeedRow>(c, check),
        Coded::FeedMembers => of::<FeedMemberRow>(c, check),
        Coded::Credentials => of::<CredentialRow>(c, check),
        Coded::PeerMappings => of::<PeerRow>(c, check),
        Coded::Decoy => of::<DecoyRow>(c, check),
        Coded::Requests => of::<RequestRow>(c, check),
        Coded::Audit => of::<AuditRow>(c, check),
        Coded::VerifyFindings => of::<FindingRow>(c, check),
        Coded::Types => of::<TypeRow>(c, check),
        Coded::Constructors => of::<ConstructorRow>(c, check),
        Coded::CtorStates => of::<CtorStateRow>(c, check),
        Coded::ValueStates => of::<ValueStateRow>(c, check),
        Coded::Fields => of::<FieldRow>(c, check),
        Coded::Relations => of::<RelationRow>(c, check),
        Coded::NamedSets => of::<NamedSetRow>(c, check),
        Coded::SetMembers => of::<SetMemberRow>(c, check),
        Coded::Indexes => of::<IndexRow>(c, check),
        Coded::IndexCtors => of::<IndexCtorRow>(c, check),
        Coded::Constraints => of::<ConstraintRow>(c, check),
        Coded::Functions => of::<FunctionRow>(c, check),
        Coded::Defaults => of::<DefaultRow>(c, check),
        Coded::Computed => of::<ComputedRow>(c, check),
        Coded::MigrationOps => of::<MigrationOpRow>(c, check),
        Coded::MigrationClauses => of::<OpClauseRow>(c, check),
    }
}

struct ReadBack;

impl Check for ReadBack {
    fn run<T: Sampled>(&self) -> Vec<String> {
        read_back::<T>()
    }
}

struct Types;

impl Check for Types {
    fn run<T: Sampled>(&self) -> Vec<String> {
        types_by_handle::<T>()
    }
}

#[test]
fn every_codec_writes_and_reads_its_samples_under_the_shipped_and_both_reversed_catalogs() {
    let failed: Vec<String> = (Coded::ALL.iter())
        .flat_map(|&c| each(c, &ReadBack))
        .collect();
    assert_eq!(Vec::<String>::new(), failed);
}

#[test]
fn every_field_handle_of_every_codec_has_its_own_constructors_declared_type_and_each_constructor_id_one_field_list()
 {
    let failed: Vec<String> = (Coded::ALL.iter()).flat_map(|&c| each(c, &Types)).collect();
    assert_eq!(Vec::<String>::new(), failed);
}
