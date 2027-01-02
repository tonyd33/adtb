# Security

This part specifies who a caller is and how the engine learns it,
what a role may do and how privileges are granted, how registered
queries carry their author's rights to callers, what the engine
reveals about rows a role cannot read, what it audits and how audit
and change history are made tamper-evident, how a database file is
encrypted at rest, and how tenants are isolated. The wire exchanges
that carry authentication are in [wire.md](wire.md#3-connection-lifecycle);
bundles, registration and the ad hoc role are in
[applications.md](applications.md).

Examples extend the running schema with invoices and with the
`Principal` of §1.1:

```adt
type Invoice { id: Key invoices, owner: Key users, total: Decimal 2 }
  = Draft
  | Sent { at: Instant }
  | Void { at: Instant }
relation invoices : Invoice key id generate sequence
```

## 1. Principals

### 1.1 The Principal sum

Every call runs on behalf of a principal, a value of the sum
`Principal`. The schema declares it at most once, with exactly these
three constructors:

```adt
type Principal = EndUser { user: Key users }
               | Service { name: Text }
               | Anonymous
```

`Service` and `Anonymous` have the shapes shown. The fields of
`EndUser` are the schema's choice: they are what an application
asserts about an end user (§1.3).

The schema's `Principal` belongs to the root namespace, not to the
module whose migration declares it, and resolves as `Principal` from
every module and every bundle. It may be declared only in the schema's
first migration: a later migration is refused at the operator that
gives a type the name `Principal`, whether by adding, installing or
renaming it, except at a `revert` that puts back the one the first
migration declared. It then takes ids from the operator log like any
declared type and changes only by operators on it. A schema that never
declares one has the default `type Principal = EndUser { name: Text }
| Service { name: Text } | Anonymous`, whose ids are the fixed prelude
ids 37 to 40 ([catalog.md](catalog.md#46-constructor-ids-of-engine-defined-sums)).
Those ids are used only by the default. `caller` always has the type
the schema's `Principal` names.

Because `Principal` is a sum, every query that decides on the caller
matches it exhaustively and decides the anonymous case explicitly. A
schema change that adds a field to `EndUser` is an ordinary operator on
the type and rechecks every query that matches it.

### 1.2 `caller`

In every registered query and registered transaction, in every
schema function, and in ad hoc text, the name `caller` is a value of
type `Principal`: the principal the call runs for. It is an implicit
parameter: no client sets it, it appears in no generated signature,
and no argument can supply or override it. Its value comes from the
session as §1.3 states; a schema function sees the `caller` of the
call that evaluates it. `caller` is not in scope in constraints, row
checks, domains, stored views, defaults, generated fields, computed
fields, delete actions or migration scripts, and a schema function or
aggregate that reads `caller` may not be reached by an index, a
constraint, a row check, a domain, a stored view, a default, a
generated field, a computed field, a delete action or a migration
script. A migration has no caller.

```adt
query my_invoices () -> Set Invoice =
  from v in invoices
  where match caller
          | EndUser p -> v.owner == p.user
          | Service _ -> false
          | Anonymous -> false
  select v
```

### 1.3 Where the principal comes from

| Context | `caller` |
| --- | --- |
| A call on a connection, with no assertion | `Service { name: r }` where `r` is the role the connection authenticated as |
| A call or transaction carrying an assertion | The asserted value, an `EndUser` or `Anonymous` |
| An in-process call with no assertion | `Service { name: "owner" }`, the schema-owner role (§2.1), which the handle acts as ([embedding.md](embedding.md#22-identity-of-the-handle)) |

An assertion is a value of `Principal` sent with a single call or with
Begin for a whole interactive transaction
([wire.md](wire.md#5-calls)), or passed in the call options in
process. Only a role holding the `assert` grant (§3.2) may send one;
from any other role the call is refused with `Denied`. An assertion of
a `Service` value is refused with `Denied`: a service principal is
always the authenticated role. The engine trusts the asserting role
for the asserted value; it does not verify it. Each asserted call is
audited with both the role and the asserted principal (§8.1).

Rulings: security/principal/sum, security/assert/connection, security/assert/asserted, security/rights/deputy/caller-bound, spec/capabilities/caller-check/refused, spec/capabilities/caller-action/refused, spec/capabilities/caller-script/refused

## 2. Authentication

### 2.1 Roles

A role is a named catalog object of one database file. Every
connection authenticates as one role; every privilege is granted to a
role. The schema-owner role (§4.6), named `owner`, is created with
the file. Roles are
created, altered and dropped by ad hoc statements
([applications.md](applications.md#7-the-ad-hoc-role)) of a role
holding `schema`; over a server the role also needs `adhoc`. Grants
are of two kinds (§3.2): relation grants on the schema's relation
variables and `grant call fn` are operators in migrations, and the
others are ad hoc statements.
`alter role R password p` takes the password as a parameter `p` of
type `Text`, so the secret never appears in statement text. A password
is normalized to NFKC before SCRAM uses it, both where the verifier is
stored and in every client that proves it:

```adt
-- given p: Text
create role web
alter role web password p
drop role web
```

Roles are rows of `catalog::roles`. A role's credentials are SCRAM
verifiers, never plaintext, kept in `catalog::credentials`, on which
no role holds a grant unless the schema owner grants it. The file also
holds one decoy key, drawn when the file is created, as the one row of
`catalog::decoy`, which only the schema owner reads and on which a
grant is refused as `Invalid`. Password authentication for a role that
does not exist or has no password runs against a decoy verifier
derived from the role's name under that key (§2.2). Every grant,
of either kind, is a row of `catalog::grants`
([catalog.md](catalog.md#26-other-catalog-relations)). Roles,
credential verifiers, the decoy key, peer mappings (§2.2) and the grants that are
deployment state (§3.2) are not part of the schema version's hash; a dump carries them in its
security section, together with the audit relation and its ledger, and
a restore reinstates them. A dump whose security section holds no
decoy key, written before the file held one, restores with the key
the restored file draws when it is created. Grants that are operators are restored by
replaying the log ([interop.md](interop.md#6-dump-and-restore)).

A grant operator names its grantee by role name, and roles are not in
the log. Applying a migration whose grant names a role that does not
exist is refused. Replaying the log, as a restore does, keeps such a grant as a dormant row of `catalog::grants`, which
allows nothing, and reports it: an open reports it as that dormant row, and a restore lists
every dormant grant of the restored file in its report. `drop role R` is refused while any grant operator in the
log names `R`, or `R` owns a bundle that is not retired or owns a
family (§3.2), or `R` is the grantor of a deployment grant, refused
naming those rows; the schema owner revokes them first. `drop role
owner` and `create role owner` are refused.

A role statement issued by a role other than the schema owner may not
reach past what that role holds. `create role R`, `drop role R`, `alter
role R password p`, `map peer ... to R`, and `unmap peer` of a rule
mapping to `R`, are refused as `Denied`, before anything is written,
when `R` is the schema owner, or when `R` holds a privilege that no
grant of the issuing role gives: a grant of the same privilege on the
same target or one covering it (§3.2, §3.3), with the grant option when
`R`'s grant has one, or when `R` owns a family, or a bundle that is not
retired, that the issuing role does not own (§3.2). A dormant grant
holds nothing. The refused
statement changes no row and is audited as a call refused for lack of
a privilege (§8.1).

Dropping a role atomically deletes its deployment grants and the peer
mappings naming it.
Other roles' peer mappings and their ordinals are unchanged. A refused
drop changes none of them.
Recreating the same role name does not restore its peer mappings;
new mappings must be added explicitly.

### 2.2 Sources

The sources a listener accepts are fixed by its transport: a
Unix-socket listener accepts peer and password, a TCP listener password
and certificate.

| Source | Transport | What proves the role |
| --- | --- | --- |
| Password | TCP, Unix socket | SCRAM-SHA-256 against the role's stored verifier; on TCP, with channel binding to the TLS session |
| Certificate | TCP | The client certificate presented in the TLS handshake, mapped to a role by the listener's peer mapping |
| Peer | Unix socket | The OS user of the peer process, mapped to a role by the listener's peer mapping |

A listener's peer mapping is an ordered list of rules from a pattern
to a role name. On a TCP listener a pattern matches the subject of the
client certificate; on a Unix-socket listener it matches the OS user
name of the peer process. Rules are tried in ordinal order and the
first match names the role; a credential matching no rule fails
authentication. A failure never reveals whether the role exists or
which check failed. Every attempt, successful or not, is audited.

A password attempt for a role that does not exist or has no password
is challenged as one for a role with a password is: its salt and
iteration count are those of the decoy verifier of the role's name
(§2.1), the same on every attempt, across a reopen and across a dump
and restore. Every failure of an attempt falls in one timing class: a
password attempt is answered only after the client's proof, which the
server checks against the stored or the decoy verifier alike, and any
other attempt, of peer or certificate or of a mechanism the listener
does not accept, is answered at its Hello; each failure is the one
`AuthFailed`, with no detail.

TCP connections are TLS from the first byte ([wire.md](wire.md#12-tls));
password authentication over TCP without channel binding is refused.

An embedding program opens the file directly and authenticates no one:
its handle acts as the schema-owner role and holds every privilege
([embedding.md](embedding.md#22-identity-of-the-handle)).

Peer mappings are deployment state, rows of `catalog::peer_mappings`
keyed by listener name and ordinal, moved and dumped with the file.
A role holding `schema` changes them with two ad hoc statements, and
neither maps to, nor removes a rule mapping to, the schema owner or a
role holding more than the issuing role (§2.1):

```adt
map peer "CN=*.web.internal" on tls_main to web
map peer "deploy" on local to deployer
unmap peer 1 on tls_main
```

`map peer PATTERN on LISTENER to ROLE` appends a rule with the next
ordinal of that listener; `unmap peer ORDINAL on LISTENER` removes
one. A pattern for a peer's OS user name is a text in which `*` matches
any run of characters. A pattern for a certificate's subject is a
distinguished name written as RFC 4514 states, and the subject is read
as one, never as text: the pattern matches a subject of the same
relative names in the same order, each of the same attributes in the
order the certificate holds them, each of the same type and with a
value the pattern's value matches. A type is written as its short name
`CN`, `C`, `L`, `ST`, `STREET`, `O`, `OU`, `UID` or `DC`, in any case,
or as its dotted identifier. An unescaped `*` in a value matches any
run of characters within that one value, never across a `,`, `+` or
`=` that separates relative names, attributes or a type from its
value; `\2a` is a literal `*`. A value written as `#` and hex matches
only a value of no string type whose DER that hex is. A pattern that
does not parse as RFC 4514 matches no certificate, and a certificate
whose subject does not parse matches no pattern.
The listener addresses and the sources each listener accepts are
open-time settings of the server process
([catalog.md](catalog.md#10-configuration)).

Rulings: net/authn/scram, net/authn/mtls, net/authn/peer, net/tls/direct, spec/password-param/text

## 3. Grants

### 3.1 Subjects of a privilege

Privileges are granted on two kinds of subject. Application roles are
granted registered queries and schema functions: calling one is the
privilege, and nothing else of the database is reachable to them. The
ad hoc role is granted constructor sets of relation variables, checked
against what its text reads and writes. Bundle owners hold
constructor-set grants too, because registration checks them (§4.2).

There are no row policies attached to relations. Which rows a call may
see or change is decided by the registered query it runs, written with
`caller` (§1.2).

### 3.2 Grant forms

The privileges are `read`, `insert`, `update`, `delete`, `retag`,
`call`, `adhoc`, `assert`, `schema`, `monitor`, `cancel`, `maintain`,
`configure`, `read_files` and `write_files`; there are no others.

Grants are of two kinds:

- Relation grants (`read`, `insert`, `update`, `delete`, `retag` on
  constructor sets of the schema's relation variables) and `grant call
  fn` are schema operators. They are written in migrations, appended
  to the log by a role holding `schema`, covered by the schema
  version's hash, printed with the schema, and restored by replaying
  the log.
- Capability grants (`adhoc`, `assert`, `schema`, `monitor`, `cancel`,
  `maintain`, `configure`, `read_files`, `write_files`), call grants
  on bundles, queries and families, and relation grants on `catalog::`
  and `sys::` relations are deployment state. They are ad hoc
  statements, not in the log and not hashed, and a dump carries them
  in its security section. Capability grants and grants on system
  relations are given by a role holding `schema`, except that only the
  schema owner grants on `catalog::credentials`; a call grant on a
  bundle or one of its queries is given by the bundle's owner or by
  the schema owner, and a call grant on a family by the family's owner
  or by the schema owner.

An operator grant written as an ad hoc statement is refused, and so is
a deployment grant written in a migration.

| Grant | Kind | Example | Allows |
| --- | --- | --- | --- |
| `call` on a bundle | Deployment | `grant call web-2.4 to web` | Calling every registered query and transaction of the bundle |
| `call` on one query | Deployment | `grant call web-2.4::login_key to support` | Calling that query |
| `call` on a family | Deployment | `grant call web::login_key to app` | Calling that query in every bundle of the family `web` |
| `call` on a schema function | Operator | `grant call fn display_name to web` | Calling the schema function directly (§4.7) |
| `read` | Operator | `grant read identities.EmailPass (user, email) to support` | Reading the listed fields of rows of the constructor set |
| `insert` | Operator | `grant insert identities.Google to web_owner` | Inserting rows of the constructor set |
| `update` | Operator | `grant update invoices.Draft (total) to web_owner` | Replacing rows of the set with rows of the same constructor that differ only in the listed fields |
| `delete` | Operator | `grant delete invoices.Void to web_owner` | Deleting rows of the set |
| `retag` | Operator | `grant retag invoices.Draft -> invoices.Sent to web_owner` | Changing a row's constructor between the sets (§5) |
| `adhoc` | Deployment | `grant adhoc to analyst` | Sending ad hoc text, queries and writes ([applications.md](applications.md#7-the-ad-hoc-role)) |
| `assert` | Deployment | `grant assert to web` | Asserting an end-user principal (§1.3) |
| `schema` | Deployment | `grant schema to deployer` | Appending migrations to the operator log; role, peer mapping and capability statements; grants on system relations (§2.1, §2.2, §4.6, §7) |
| `monitor`, `cancel`, `maintain` | Deployment | `grant monitor, cancel to oncall` | Operational commands ([catalog.md](catalog.md#9-operational-commands)) |
| `configure` | Deployment | `grant configure to dba` | Changing file settings with `set setting` ([catalog.md](catalog.md#10-configuration)) |
| `read_files`, `write_files` | Deployment | `grant read_files to loader` | Reading files within `file_roots`, and writing exports within `export_roots`, through a server; a registered query's file reads are checked against its bundle owner ([interop.md](interop.md#3-file-scans)) |

A bundle name is `FAMILY-VERSION`, where `VERSION` is the digits and
dots after the last hyphen: `web-2.4` is version `2.4` of the family
`web`. A family name that is itself of that form, as `web-2` in
`web-2-1.0`, is refused at registration. A family's owner is the role that registered its first bundle;
only that role or the schema owner may register a bundle into the
family. A call grant that names a family resolves the query in every
live bundle of the family when it is granted and records the one
signature, its parameter and result types, that the live bundles
declaring it share. The grant is refused, naming the live bundles of
the family, when none of them declares the query or two of them
declare it with different signatures. It then covers every bundle of
the family, registered then or later, whose signature for the query
equals the recorded one. Two signatures are equal when each named type
in them has the same type id and the same constructor ids and field
ids, and each anonymous type has, position by position, the same
constructors and fields under the same rule; a bundle whose signature
differs in anything is not covered. The recorded signature names its
types as they stand at a log version, the highest version a live
bundle declaring the query pins, and stands for the ids those names
had at that version. A grantee holds one family grant per family,
query and grantor, with the latest recorded signature: granting it
again with a signature of other ids records it anew and replaces the
row, granting it again with a signature of equal ids keeps the row
and its version, `revoke call web::login_key from app` deletes it,
and a bundle that is live again with an earlier signature is not
covered. A family grant or revoke may write its signature as its
row's target does
([catalog.md](catalog.md#26-other-catalog-relations)); such a target
is compared with a row by the ids its names have at its own version,
not by its text, and a grant is refused unless its signature has the
ids of the one the live bundles share. A live bundle with no callables
declares nothing; one whose signature cannot be read refuses the grant,
naming it, until it is presented at an open or retired. `grant call
web`, naming a family and no query, is refused.

A call grant on a bundle or query is refused, naming the target, when
the bundle is not registered or is retired, or the query is not a
registered query or transaction of it; a schema function a bundle
imports takes `grant call fn`. A superseded or expired bundle stays
grantable. A role that may not give the grant is refused with `Denied`
whether or not its target exists.

Any grant may end in `with grant option`, which lets the grantee grant
it on. A grant with grant option that would close a cycle, its grantee
being its grantor or a role its grantor's option descends from, is
refused. A grantee holding a relation grant with grant option extends it
only through the bundles it registers, whose callers then act within
it under definer rights (§4.1). It never appends grant operators on
that account: only a role holding `schema` appends them. A family
grant with grant option lets its holder give the query of a bundle
exactly while that bundle's signature equals the recorded one, and a
regrant with other ids is refused, naming the rows, when rows given
under the old signature would be left uncovered. `revoke`
takes the same forms and is of the same kind as the grant it revokes.

Each grant is a row of `catalog::grants`, identified by its grantee,
privilege, grantor and target
([catalog.md](catalog.md#26-other-catalog-relations)): for a relation
grant or `grant call fn`, the catalog ids of the relation variable,
constructors or named set, fields, excepted pairs and function its
target names; for a call grant on a bundle or one of its queries, the
bundle's name and the query's; for a call grant on a family, the
family, the query and the ids of its signature. The grantor of
an operator grant is the schema owner. The row's
target text names what the grant covers as it stands, in current
names, after the carrying of §3.6. A grant or revoke may write its
target in that text, `frozen` field lists, `C.f` field names and a
retag's `except` pairs included
([syntax.md §10](syntax.md#10-grants-and-roles)). A grant of a row the
grantee already holds from the same grantor adds no row: given with
`with grant option` it adds the option, and given without it leaves
an option held by an active grant in place.

A revoke's target is resolved against the schema to the ids it names
before it is compared, so `grant read identities.EmailPass
(email, user)` is revoked by the same text. A revoke matches each row
of its grantee, dormant rows included, whose privilege and target are
the revoke's, with three widenings: a revoke without a field
list matches every row of that privilege on its constructor set
whatever fields the row froze, a revoke of a retag without `except`
matches every row with those two sides whatever pairs it excepts, and
a revoke of a family call grant without a signature matches the
family row whatever its signature. An operator revoke acts as the
schema owner, the grantor of every operator grant: a role holding
`schema` revokes any operator grant through a migration, and
replaying the log needs no revoking role. A deployment revoke deletes
the matching rows the revoking role granted; one by the schema owner
deletes the matching rows of every grantor. Only a row's grantor or
the schema owner revokes it. A revoke is refused, naming the revoke, when it
matches no row it may delete, and refused, naming the rows, when a
row it deletes held a grant option that rows of another grantor rely
on: rows whose grantor is the deleted row's grantee, of the same
privilege, on a target the deleted row covers, unless a remaining row
of that grantee from another grantor holds the option and covers them.
In a migration, a refused revoke refuses the migration, and whether a
revoke leaves such a row is judged at the migration's end.

Removing only a grant option is a revoke, then a grant of the same
target text without the option. For an operator grant (a relation
grant or `grant call fn`) both are in one migration, and §3.5 checks
the grants after it. For a deployment grant they are two statements.

A relation grant names a relation variable and a
constructor set, written explicitly or by a named set; the relation
variable alone means every constructor of it, including constructors
added later. A grant on a named set covers a constructor that joins
the set when the constructor is added
([evolution.md](evolution.md#42-add-a-constructor)); a grant on an
explicit list covers exactly the listed constructors.

### 3.3 Field lists

A `read` or `update` grant may list fields after the constructor set.
Without a list it covers every field the constructors have when the
grant is applied; a field added later is covered only by a new grant.
A grant naming the relation variable alone, without a field list, also
covers every field of each constructor it gains. A grant on a named set
covers a constructor that joins the set: without a field list, every
field the constructor has when it joins; with one, the listed fields
the constructor has. A listed field is a header field of the sum, or a
field every constructor of the set declares, named alone, or `C.f`,
field `f` of a constructor `C` of the set. A list written `frozen (…)`
states the fields of a grant without a list: the grant is one without
a list whose fields, when applied, were those listed. Grants of one
privilege on one constructor set without a field list, applied when
the set had different fields, are separate rows, one per frozen field
set. `insert`, `delete` and `retag` take no field list.

A query reads a field when its evaluation inspects the field's value:
it projects the field, compares it, aggregates it, groups or orders by
it, chooses a branch by it, follows a reference held in it, or returns
or compares a row or binder holding it whole. Evaluation is call by
value ([semantics.md §5.3](semantics.md#53-binding-and-functions)): the
value a `let` binds and each argument of a call are evaluated whether
or not they are used, and read what their evaluation inspects.
Evaluating a variable, or passing a row whole to a function, inspects
none of its fields; the body of a function the schema declares with a
body reads the argument as it inspects its parameter, so passing a row
to such a function that uses some fields of it reads only those, and
passing it to one that ignores it reads nothing. An insert with
`rejects into` reads each row of its source relation whole, since a
rejected row is stored as text
([interop.md §4.5](interop.md#45-rejects)). The argument a function
value is applied to, and each argument of a Wasm or host function, is
read whole. Matching a row and using only some fields of its binder
reads only those fields. Code reads nothing only where evaluation never
reaches it: the branch of an `if` whose condition is written `True` or
`False`, or an arm of a `match` on a constructor written in place, that
is not taken. Any other branch, and the body of a function value
outside such a branch, whether or not it is applied, reads what it
would inspect. The key
field of a relation is read whenever a row is ranged over. Rows of one
relation read at one state are equal exactly when their keys are, so
merging only such rows, as a union or the result of a comprehension
does when it drops duplicates, reads their key and no other field of
them. A group reads its key, the value it groups of each row, and of that
value what an aggregate or the `select` inspects; it reads its rows whole
only where the result keeps them. An aggregate over several generators
reads what its value and condition inspect. This
definition of reading serves
grants, translation across migrations
([evolution.md §7.2](evolution.md#72-translation-is-decided-at-apply))
and enabling a constructor
([evolution.md §8.1](evolution.md#81-enabling-a-constructor)).

A query that reads a field outside the role's grants is refused, naming
the field, and `rejects into` for a field read only by it, to a role
that reads the schema catalog relations and with one fixed `Denied` to
any other. The key field of a relation is granted
implicitly with any `read` on the relation.

### 3.4 Grants are exhaustive over the granted set

The own key of a row read from `r.S` names a row of `S`, so a path or
a `match` through it follows into the constructors of `S` alone. The
key of a row given to a function, held in a record or a group, or
bound by a pattern, may name a row of any constructor of `r`:
following it needs `read` on each of them.

A query that ranges over, follows a reference into, tests the
existence of, or aggregates over a constructor relation the role is
not granted is refused. A role granted part of a sum ranges over the
part it holds, and its matches are exhaustive over that part:

```adt fragment
grant read identities.EmailPass (user, email) to support
grant read identities.Google (gid) to support

from i in identities.(EmailPass | Google)
select match i | EmailPass e -> e.email | Google g -> g.gid      -- admitted
from i in identities.EmailPass select i.hash                     -- refused: reads EmailPass's hash field

from i in identities select i                                    -- refused: reads identities.Apple
from i in identities.Google select i                             -- refused: reads Google's user field
```

The example starts at version 12, after migrations 0011 and 0012 have
added and enabled `Apple`.

No query is admitted whose meaning would depend on rows being hidden
from it. Adding a constructor to the sum leaves `support`'s queries
unchanged unless the constructor joins a set `support` was granted by
name.

### 3.5 When grants are checked

Ad hoc text is checked against the role's grants each time it is
checked against the schema. A bundle is checked against its owner's
grants at registration and again whenever the schema or a grant
changes. A revoke that would leave a live bundle reading or writing
what its owner no longer holds is refused, and nothing waits: the
refusal names each such bundle, and the revoke succeeds only when
issued again after every one of them is retired, superseded or
expired, the release condition of a refused migration
([evolution.md](evolution.md#32-checks-at-apply)). After the refusal
the engine sends the `BlockingMigration` notice to the sessions bound
to each named bundle for the `BlockingNoticePeriod` setting
([catalog.md](catalog.md#45-notices)). The same holds for a
migration that removes a grant option some live bundle's registration
relied on.

A refusal for a missing grant is judged apart from the transaction it
is met in: a grant or a revoke that commits meanwhile has no place in
the order of that transaction, which goes on after the refusal as if it
had not asked.

### 3.6 Grants across schema changes

Structural operators carry grants to the constructors they produce
([evolution.md](evolution.md#4-operators)):

| Operator | Effect on grants |
| --- | --- |
| Rename | Every grant follows the renamed constructor, field or set |
| Split | Each new constructor receives the old constructor's grants on the fields its routing carries whole, under their new names; a field the routing computes is not covered |
| Merge | The merged constructor receives a grant only where every source constructor was granted the same fields under it; otherwise the migration is refused unless grant operators in the same migration state the merged constructor's grants |
| Nest, unnest | Grants are carried to the fields as moved; a nest is refused as a merge is, and also when a grant covers some but not all of a source's fields |
| Move a field to the header with a fill | A grant on the moved field covers the header field only when, on every other constructor the grant covers, the fill carries whole a field the grant covers, and the grant also covers each field an arm's pattern constrains, and every field of the source and of the header when an arm has a guard; otherwise no grant covers the header field |
| Remove | Grants on the removed constructor or field are dropped |

A `read` or `update` grant that a carry leaves covering no field is
dropped by that migration. No other grant is dropped without a `revoke`:
one that covers fields the engine declares, as those of a relation of
`RejectedRow`, stands while its relation does.

A merge or nest compares its sources' grants across every grant of the
role: sources covered by separate grants, or told apart by the pairs a
`retag` grant excepts (below), are granted unalike, and the migration
is refused unless grant operators in the same migration restate that
privilege on the product. For a `retag`, the grant operators restate it
only when their sides cover, together, each ordered pair of two
constructors the carry could not decide: the product with each
constructor the excepted pairs tell its sources apart from, in the
direction they do, and the product with each constructor the other side
of a grant covering only some of the sources covers. The refusal names
the `retag` grants that state those pairs.

A merge's discriminator, and the nesting field of a nest of several
sources, is covered by a `read` grant that covers every source, and by
an `update` grant only when the role also holds `retag` between every
ordered pair of the sources. The merge or nest that undoes a split or
unnest at a `revert` covers it by no grant: a role reads it again only by
a grant the revert gives back.

A role reading a product of a split or unnest learns from the
product's constructor which arm of the routing each row took, whether
or not it was granted the fields the routing reads.

A `retag` grant whose two sides both cover a split's or unnest's
source keeps the pairs between two products of that source only when
the role also holds `update` on every field of the source that the
routing reads: each field a pattern constrains, every field of the
source and of the header when an arm has a guard or a body other than
one constructor with its fields listed, such as `if c then a else b`
or `C { x with f: v }`, and the nesting field of an unnest. Otherwise
the grant keeps its constructor sets as written and excepts each
ordered pair of two products. Excepted pairs follow their constructors
through every later operator, a replaced constructor becoming every
product it reaches; a constructor added later is covered as the
constructor sets cover it. A `revoke` of the `retag` naming its two
sides as its current target reads them removes it, whatever pairs it
excepts.

Applying a migration rechecks every live bundle's owner against the
grants as they stand after it, and the migration is refused if a
bundle would read or write what its owner no longer holds.

Rulings: security/subject/queries, security/subject/relations, security/grain/ctor-set, security/fields/field-list, security/grain/partial/refuse, security/policy/in-queries, net/adhoc/principal, ops/admin/role/capabilities

## 4. Registered queries and definer rights

### 4.1 Definer rights

Every bundle has an owner, the role that registered it. A registered
query or transaction runs with its bundle owner's relation grants: a
caller needs only the `call` grant on the bundle or on the query, and
the query reaches every row its text selects within the owner's
grants. A schema function evaluated inside a registered query or
transaction runs with the same bundle owner's grants. Registered
queries are the only path by which an application role touches data.

```adt
grant call invoices::my_invoices to web
```

`web` can run `my_invoices` and nothing else; the rows it gets are
those the query selects for `caller`.

The schema owner and a bundle's owner call its queries and transactions
with no call grant. A family's owner has that right only on the
bundles it owns. The rights of a call, its grant or those of ad
hoc text, and the state of its bundle are checked when it is submitted
and again after its last wait before it runs, whether for a worker, for
memory, for an earlier request of its transaction, for a safe snapshot
or for another change of roles or bundles. A revoke stops no call that
runs, only one that waits so. A call that has begun to change something
finishes, whatever is revoked meanwhile: one that waits for a row it
writes, or for the vacuum it asked for, runs on. A
retry after a serialization failure is a new run, checked as the first.

### 4.2 What registering requires

The registering role must hold, with grant option, every relation
grant the bundle uses: `read` on every constructor set and field read
by its queries or by any schema function they reach, directly or
through other functions; `insert`, `update` and `delete` on what its
transactions write; and `retag` on every pair of constructor sets its updates can
move a row between (§5). Registration is refused otherwise, and the
refusal lists every missing grant.

```adt
register bundle "bundles/web.adb"
```

```text
refused: admin_dump reads identities.EmailPass (hash); web_owner lacks read with grant option
```

`register bundle` is a command ([catalog.md](catalog.md#91-commands)),
issued here by `web_owner`; `adtb register` wraps it. Through a server,
it also needs `read_files`: a role lacking it is refused with
`Rejected { reason: Denied {..} }` before the file is read.

### 4.3 Parameters do not choose the principal

A definer query returns whatever its parameters select to anyone
holding its call grant. The principal a query authorizes against is
`caller`, which no parameter can supply (§1.2). A query that takes a
key as a parameter and should return only the caller's rows must test
`caller` itself:

```adt
query invoice (k: Key invoices) -> Set Invoice =
  from v in invoices
  where v.id == k
    and match caller
          | EndUser p -> v.owner == p.user
          | Service _ -> false
          | Anonymous -> false
  select v
```

### 4.4 Retiring a bundle

A live bundle is retired by the command `retire bundle web-2.3`,
issued by its owner or by the schema owner. No other role may retire
it, whatever other privileges it holds. The same two roles may issue
`supersede bundle web-2.3 by web-2.4`, which marks the bundle
superseded by a live bundle of the same family
([applications.md](applications.md#44-supersession)).
Retirement and supersession are deployment state in
`catalog::bundles`, not operators in the log.

### 4.5 Ad hoc rights

Ad hoc text runs with the rights of the role that sends it. Its reads
are checked against that role's own grants (§3.4), and its writes,
including a `transact` block sent as one ad hoc call, need the role's
`insert`, `update`, `delete` and `retag` grants for what they write.
Constraints hold for ad hoc writes as for any other.

Text that calls a schema function needs the role's `grant call fn`, and the
function's reads are charged to the role. A role that does not read the
schema catalog relations names only relations it holds a grant on, and the
types and constructors those relations reach; any other name answers the same
`Denied` whether it exists or not. Such a role can still tell the fields of a
type it may name, and a reference it may read prints the name of its target.
A command a capability allows, such as `vacuum items` under `maintain`, names
any relation, and `reindex` says when a relation has no index on the fields it
names. Reads beside such a command stay charged.

### 4.6 The schema owner

One role per database file is the schema owner. Only it, and roles it
grants `schema` to, may append migrations to the operator log
([evolution.md](evolution.md#1-the-operator-log)). The schema owner owns
every relation variable and holds every relation grant on it with
grant option; every other relation grant derives from it.

### 4.7 Schema functions called directly

A bundle that calls a schema function directly imports it with
`import fn display_name`, which gives the function an ordinal in the
bundle. A connection bound to that bundle may then call it when its
role holds `grant call fn NAME`; the call grant on the bundle covers
its registered queries and transactions only. A function called
directly runs with the schema owner's relation grants, and with
`caller` bound to the caller's principal (§1.2), so it authorizes rows
as a registered query does.

```adt
-- 0013
grant call fn display_name to web
```

Rulings: security/rights/definer, security/rights/deputy/caller-bound, security/register-priv/holds-reads, security/retire-priv/owner-or-admin, security/schema-priv/owner

## 5. Retag privileges

Changing a row's constructor is privileged separately from creating
and deleting rows. `grant retag r.S -> r.T` allows a write to replace
a row of a constructor in `S` with a row of a different constructor in
`T` of the same relation variable. `insert` on `T` and `delete` on `S`
neither imply nor are implied by it. An update that keeps the
constructor needs `update` on that constructor. A `retag` grant whose
two sides are constructor lists and allow no pair of two different
constructors, as `grant retag r.A -> r.A`, grants nothing and is
refused, naming it.

```adt
-- 0013
grant retag invoices.Draft -> invoices.Sent to web_owner
grant retag invoices.(Draft | Sent) -> invoices.Void to billing_owner
```

The grants form a state machine over the constructors. A registered
transaction is checked at registration: for every `update` over the
sum, each arm of its `set match` names the constructor it reads and
the constructor its result has, and every pair where they differ must
be covered by a `retag` grant of the bundle owner. In

```adt
txn send (k: Key invoices, t: Instant) -> Key invoices =
  transact
    update v in invoices where v.id == k
    set match v
      | Draft d  -> Sent { d with at: t }
      | Sent s   -> s
      | Void x   -> x
    return k
```

the only pair is `Draft -> Sent`. Arms returning their binder leave
the row unchanged and need no grant. A referential action that retags a referrer
([writes.md](writes.md#7-delete-actions)) runs with the rights of the
schema owner, which declared it.

Rulings: security/transition/transition

## 6. Leaks

### 6.1 Constraint violations

A change set that violates constraints fails naming one constraint:
the violated constraint with the smallest name, with `KeyViolation`
when it is a key and `Violated` otherwise.
Its report holds the rows of that constraint's denial query that the
caller may read, and the number of rows redacted: rows that touch a
constructor set or field the caller may not read are left out, and
carry no key, constructor or field. What a row needs read depends on
what the constraint is:

| Constraint | A row is shown to a caller that may read |
| --- | --- |
| A `constraint` or `check` | Everything its query reads |
| A unique, a reference | Every field of the row's constructor |
| The domain of a newtype | The field of the row that holds the value |
| A key | Every row of the relation; otherwise the key of `KeyViolation` is empty |

For a registered call the caller's
rights are its bundle owner's; for ad hoc text they are the sending
role's own grants ([wire.md](wire.md#11-errors)). In process no row is
redacted for a privilege, since the handle holds every one.

### 6.2 Statistics, plans and conflicts

Statistics, query plans and conflict details describe rows. Reading
any `sys::` relation, `catalog::plans` or the plan of another
principal's query needs `monitor` or a `read` grant on the relation;
`monitor` shows counts, timings and plan shapes. A column whose values reveal keys or field values of a
constructor relation also needs `read` on that constructor relation's
rows and fields: `value` of `sys::field_values`, `keys` of
`sys::conflicts`, `witness` of a `Violation` in `sys::verify_findings`,
the columns of `catalog::audit` that hold values of rows (§8.2)
and the probe bounds and literal parameter values in `text` and
`document` of `catalog::plans` and of explain results. A query that
reads such a column without that `read` is refused with `Rejected {
reason: Denied {..} }`; a query that reads only the other columns is
not ([catalog.md](catalog.md#14-visibility)). Conflict details beyond
the caller's own side of an aborted transaction need `monitor`
([catalog.md](catalog.md#64-conflicts)).

### 6.3 What is out of scope

The engine does not hide timing, the occurrence of serialization
aborts, or resource use. What a registered query reveals through its
result, its faults or a uniqueness refusal is the behaviour of that
query, and is reviewed with its bundle.
A role holding a write grant can tell whether a row it references exists from
the constraint's failure.

Rulings: security/leak/opaque-errors, security/leak/hidden-stats, ops/conflicts/leak/admin-only

## 7. Catalog visibility

The catalog is relations ([catalog.md](catalog.md#1-system-relations)),
under the same grants as any others: there is no filtering of catalog
rows by role, and rows are never silently omitted. A query reading a
column the role may not see is refused. An application reads the catalog only through registered
queries, whose bundle owner must hold `read` on the catalog
constructor sets they read. The ad hoc role is granted catalog
constructor sets like any others. A grant on a `catalog::` or `sys::`
relation is deployment state, an ad hoc statement of a role holding
`schema`, never an operator in a migration (§3.2):

```adt
grant read catalog::constructors to analyst
```

Rulings: security/catalog/open

## 8. Audit

### 8.1 What is audited

The engine records:

| Event | Recorded with |
| --- | --- |
| Authentication, successful or not | Role tried, source, listener, outcome |
| Grants and revokes, role changes, peer mapping changes | Statement, by whom |
| Bundle registration and retirement | Bundle, version, owner, by whom |
| Every schema operator appended to the log | Version produced, author |
| Every call of a registered query, transaction or schema function, and every ad hoc call | Connection role, `caller`, bundle and query or the ad hoc text, arguments, outcome |
| Every call refused for lack of a privilege, a Commit and a request sent again whose role may not read its reply among them | Connection role, `caller`, bundle, query |
| Every committed change set that stores a row of a user relation | Commit position, `caller`, where the commit came from, the digest of the change set |
| Every export of a ledger digest | The digest exported |

A database quarantined whole writes nothing, so nothing is audited while
the quarantine holds ([catalog.md](catalog.md#112-quarantine)).

While a constructor of `catalog::audit` is quarantined, a call that writes
data fails with `Quarantined`, since a change must not commit unrecorded.
A read, a refusal and `verify` answer, and their rows are not written.

An authentication attempt is a Hello the server admits that names a
mechanism; it writes one `Login` row when it is answered, `Ready` or
`AuthFailed`, and none when the connection ends before the answer. The
row's `role` is the role the Hello names, `source` the mechanism and
`listener` the name of the listener that accepted the connection.

Every commit that stores a row of a user relation writes one `Commit`
row, in process included, a migration that rewrites rows included and a
change of a catalog relation whose delete actions reach user rows
([writes.md](writes.md#72-when-an-action-runs)) included. A
commit that changes only catalog and engine relations writes none: its
own event row, if any, describes it. Neither does a restore or a
compaction copying the rows of its source.

A call in process has no connection role and writes no `Call` row. A call
that never starts, refused `Overloaded` or `TransactionBusy` or stopped by a
close, writes none.

### 8.2 The audit relation

Audit records are rows of the catalog relation `catalog::audit`,
durable and serializable like any catalog relation, whose type is a
sum of event kinds:

```adt
type AuditEvent { seq: Key catalog::audit, at: Instant, role: Text, principal: Text }
  = Login    { source: Text, listener: Text, outcome: Outcome }
  | Grant    { statement: Text }
  | Register { bundle: Text, version: I64 }
  | Retire   { bundle: Text }
  | SchemaOp { version: I64 }
  | Call     { origin: Origin, args: Bytes, outcome: Outcome, reason: Option Text }
  | Denied   { origin: Origin }
  | Commit   { position: Position, origin: Origin, changes: Bytes }
  | Truncate { through: I64, digest: Bytes, reached: Position }
  | Export   { digest: Bytes }
relation catalog::audit : AuditEvent key seq
type Origin = Registered  { bundle: Text, query: I32 }
            | Function    { name: Text }
            | AdHoc       { text: Bytes }
            | Interactive
            | Migration   { version: I64 }
type Outcome = Succeeded | Failed { error: Error }
```

Every row carries the time it was written, the connection role and
the principal in a frozen form: the canonical text of the `Principal`
value ([interop.md](interop.md#1-textual-value-syntax)), holding no
reference, so deleting a user or changing `Principal` leaves audit
rows as written. A failed login records `Anonymous`. `origin` says what
ran: `query` is the ordinal of the registered query or transaction in
its bundle, or 0 for a refused binding, `name` a schema function called
directly, and `text` the BLAKE3-256 hash of ad hoc text. That hash
takes in the literals of the text, so a reader who guesses a text can
confirm it. The `origin`
of a `Commit` row is `Registered` only for the commit of one call of a
registered query or transaction, `AdHoc` only for the commit of one ad
hoc text, `Interactive` for the commit of a transaction its client
began and committed, its statements sent one at a time, in process or
over a session, and `Migration` for the commit of a migration, `version`
the schema version it produces. The `Commit` row of a role, grant or peer
mapping statement or of a command is `AdHoc` with the hash of its text, and that of a
change no text states, a registration or one the engine makes by itself, is
`AdHoc` with `text` of no bytes. `args`
is the BLAKE3-256 hash of the call's arguments in the wire encoding at
the bundle's pinned version ([wire.md](wire.md#4-value-encoding)). For
ad hoc text, `args` hashes one line `name=value` per parameter, the
value in its canonical text ([interop.md](interop.md#1-textual-value-syntax)),
the lines sorted by name and each ending in a line feed; the parameter
given as the passphrase of `dump` or `restore` (§9.5), or as the
password of `alter role`, is left out. A
text that does not parse, whose passphrase operand is not a bare name,
or with a value that does not print or a type outside the schema,
hashes the parameter names alone instead: each name followed by a zero
byte, sorted.
`changes` is the BLAKE3-256 hash of the commit's change set in the
encoding at the commit's catalog version, laid out as the `changes` of
a FeedChanges message ([wire.md](wire.md#93-feed-messages)): each
constructor relation of a user relation the commit changed, in order of
relation variable id and then constructor tag, with its rows inserted
and its rows deleted, each list in ascending order of the rows'
encodings. The change set of a migration holds the rows it deletes
encoded at the version it migrates from, and the rows it inserts at the
version it produces. `outcome` is
`Succeeded`, or `Failed` with the error value returned
([wire.md](wire.md#11-errors)), and `reason` is the name of the
constructor of that value's reason, such as `KeyViolation`, or `None`
for a call that succeeded; it holds no value. `position` is the commit position, and
`version` the schema version produced or pinned. `Truncate` records an
archive and truncation through the sequence number `through` of the
commits at or before the position `reached`, with the digest that covers
it. `Export` records an export of the head
digest by `ledger digest` (§8.3), `digest` the digest exported. A
bundle's queries are named by ordinal; the name is in the catalog row
of the bundle at the recorded version. The audit rows of a
transaction that commits, its `Commit` row included, are written
inside that transaction's commit. The rows of a denied or failed call
are written by the engine in its own system transaction, which commits
although the call does not, so a denied or aborted call is recorded.

These columns hold values of rows, or a hash that takes them in:

| Event | Holds values of rows | Holds none |
| --- | --- | --- |
| `Call` | `args`, `outcome` | `origin`, `reason` |
| `Commit` | `changes` | `position`, `origin` |
| `Truncate` | `digest` | `through`, `reached` |
| `Export` | `digest` | |
| Every other | | Every column |

The header's columns hold none. A query may read a column that holds
values of rows only under the column rule for catalog relations: with
`read` on every constructor and field of every relation outside the
modules of the engine ([catalog.md](catalog.md#14-visibility)). A role
that reads `catalog::audit` and no more so learns which calls failed and
for what reason by name.

No role may insert,
update or delete rows of `catalog::audit`; it is read through grants like
any relation, and matched exhaustively like any sum.

The engine never prunes `catalog::audit`. A role holding `maintain`
and `write_files` may archive and then truncate a prefix of it with
the command `archive audit`, up to a sequence number covered by a
ledger digest that has been exported (§8.3); the archive and the
truncation are recorded as an audit event themselves. The command is
available over the server and in process, and `adtb audit archive`
wraps it.

```adt
archive audit through 991204 to "audit-2026-10.txt"
```

`archive audit through n` archives every row whose `seq` is at most
`n`. It is refused as `Invalid`, before anything is written, when no
such row is left, when the rows one commit wrote lie on both sides of
`n`, naming the greatest number below `n` that splits none, and when
such a row lies in an entry no sealed block holds (§8.3), and when
such a row lies in an entry of a block numbered after the block of the
last recorded export (§8.3), naming that export, or no export is
recorded. The file it
writes, which must not exist, holds what the `audit` entry of a dump
holds ([interop.md](interop.md#6-dump-and-restore)) of what leaves the
database: the document of the rows archived, the descriptor of each
commit that wrote them, and the seal of each block numbered below the
first block that keeps a row. Its `Truncate` row holds `through`, which
is `n`, and as `digest` the head digest of the last block whose seal
has left the database, by this archive or an earlier one, or no bytes
when none has: the block number and its last commit position's epoch
and LSN, each as eight little-endian bytes, then the block hash. As
`reached` it holds the commit position the archive's snapshot reached: the
archive takes every row numbered at most `n` of each commit at or before
it, and none of a later commit, which may have drawn a lower number and
committed while the archive ran. The
next block sealed after that block is numbered on from it and chains
to its hash. The file appears at its path only once the archive
commits: an archive that does not commit leaves no file, and one that
commits but cannot rename its file into place is refused as `Invalid`
naming the file it wrote beside the path.

### 8.3 Ledger

Commit change sets, schema operators and audit records are hashed into
a chain of blocks:

- Each commit that writes rows of `catalog::audit` contributes an
  entry, and a commit writing none contributes none. The entry's hash
  is the BLAKE3-256 hash of its commit position, the epoch then the LSN,
  the count of the audit rows its commit wrote, the `seq` of each in
  ascending order, each integer as eight little-endian bytes, and the 32
  bytes of the hash of those rows. The hash of the rows is the BLAKE3-256
  of their wire encodings ([wire.md](wire.md#4-value-encoding)), one after
  another in `seq` order, the `Commit` row, which holds the hash of the
  change set, included. Each row is encoded at the catalog version its
  block records; a release that does not encode that version reports the
  block, naming the version, and judges none of its entries. The ledger keeps the hash of each entry's rows with the
  block, beside the entry's hash, so the entry's hash is checked once an
  archive has removed the rows. BLAKE3-256 is the function schema version
  hashes use.
- A block holds the entries of consecutive commits in commit order, at
  most 1024, and closes within 1 second of its first entry's commit
  and on clean shutdown. Blocks are numbered from 0. Its hash is the
  BLAKE3-256 of the previous block's hash (32 zero bytes before block
  0), the block number, the first and last commit position, each
  position its epoch then its LSN, and the Merkle root of its entries'
  hashes in commit order, each integer as eight little-endian bytes.
  The root is the Merkle tree hash of RFC 6962 with BLAKE3-256: of no
  entry the hash of no bytes, of one the hash of a zero byte and the
  entry's hash, and of `n` more the hash of a byte 1, the root of the
  first `k` and the root of the rest, `k` the largest power of two
  below `n`.
- The head digest is the block number, the last commit position and
  the block hash.

The digest is exported by the command `ledger digest` and by a periodic
push to a configured sink, to be kept outside the database. `ledger
digest` returns the head digest of the last sealed block, or, when
`archive audit` has removed every sealed block, the `digest` of the
latest `Truncate` row; it is refused as `Invalid`, before anything is
written, when there is neither. It fails with a storage failure naming
the commit of an entry past that head and a row of it, before anything
is written, when that entry cannot be sealed because the row is gone or
has no wire encoding; no block holding the entry is sealed, a clean
shutdown fails naming them, and from the first seal that fails until
one succeeds `sys::verify_findings` holds a `Structure` finding naming
them ([catalog.md](catalog.md#111-verification)). Each export is recorded in the ledger:
the command writes an `Export` row holding the digest it returns, in a
transaction of its own, and that row is ledgered as any. `adtb ledger
digest FILE` runs it on a database file and prints the block number,
the last commit position and the block hash in lowercase hex. Verifying
recomputes the chain from the file and its audit archives and compares it
with a digest kept elsewhere:

```sh
$ adtb ledger digest app.adt
block 9912  position 3/1204411  3f9a...
$ adtb ledger verify app.adt --digest digests/2026-10.txt
3 rows lie in entries past block 9907, the digest's: the digest does not vouch for what they state
```

`adtb ledger verify` only reads: it changes no byte of the file or its
log, whether it finds something or not, and needs permission only to
read them. It refuses a file that needs recovery, which its last use
left by ending without a clean close, and exits with status 2 saying so;
any open of the file to write recovers it. It forces nothing to the
device either, so what it shows may be of commits that a loss of power
still takes, when no open to write has come since the process that wrote
them ended.

Tamper evidence detects a change to history before the last exported
digest; it does not prevent one. What an archive removed counts as
archived, when the archives are not given, only by a `Truncate` row in
a block numbered at most the digest's, and an entry only when each of
its numbers is at most that row's `through` and its commit position at
most that row's `reached`. What only a later `Truncate` row accounts
for, the deletion of a row or a block an editor hides behind a row of
its own among them, is a finding that says that the digest does not
cover the archive: give the archives, or a digest exported after it. A
commit of which some rows are gone and some are left is a finding
whatever `Truncate` row covers it, since an archive takes every row of
a commit or none. So is an entry whose numbers, or whose hash of its
rows kept with the block, were changed, whether its rows are there or
gone. A block starts after the last position of the block before it, so
one that does not is a finding, whatever its number: a commit added to
history before the digest's position is found wherever it is put.

A digest covers the audit rows of the entries at or before its block. Rows
of later entries, sealed or not, are not vouched for, whatever `seq` and
`at` they hold: either can be made to look old, and only the position of a
row's entry says that it came after the digest. `adtb ledger verify` prints
how many such rows there are when there are any, on a line of its own after
the findings, and its exit status does not depend on them. The rows of user
relations are not in the ledger, which holds the hash of each change set:
an edit of a user's row in the file is no finding of it. Nor is an edit of
an index of `catalog::audit`, which `verify` finds
([catalog.md](catalog.md#111-verification)), or of a version of an audit row
that is no longer current, kept for reads of the past.

One change stays hidden when the archives are not given: archived rows are
written back unchanged, for an entry the archive left in the file. Give the
archives to find it.

Rulings: security/audit/auth, security/audit/ops, security/audit/calls, security/audit/writes, security/audit-store/relation, security/tamper/ledger, spec/audit-relation/seq, security/dump-key-audit/param-only-omitted

## 9. Encryption at rest

### 9.1 What is encrypted

A database file is created encrypted or not; the choice is a format
setting ([catalog.md](catalog.md#10-configuration)). In an encrypted
database everything the engine writes to the data file and to its log
is encrypted, except the file header and the fields of each page and
log block that §9.2 keeps in clear. The file header holds in clear the
format settings, the KEK source of §9.3 with what it records, and the
DEKs, each wrapped by the KEK.

Query memory beyond its budget spills first to pages of the page
pool, which are encrypted as any page of the file when written, and
then to spill files in the spill directory, encrypted under a key
generated per process and never stored.

### 9.2 Cipher and nonces

Pages and log blocks are sealed with XChaCha20-Poly1305. A log block's
number, its batch sequence number and its batch's block count stay in
clear as its associated data, so recovery can find whole batches
without the key. Each write of
a page draws a fresh random 192-bit nonce from a cryptographic random
source and stores it with the page, so a page rewritten without a new
log position still never reuses a nonce under its key. The page
header keeps the page number, the page's log position, its format, its
kind and its DEK version in clear. A page's associated data is exactly
those header fields and the file id, so a page moved to another place
or another file, or with any of them altered, fails its tag.

A page replaced by an older valid ciphertext of itself carries an
older log position under a valid tag. It is detected only by the
check of page log positions against the log during recovery
([catalog.md §11](catalog.md#11-integrity-and-maintenance)); outside recovery,
detecting such a rollback is out of scope.

The 16-byte authentication tag replaces the page checksum: a page
whose tag fails is a corrupt or forged page and is handled as a
detected corruption ([catalog.md](catalog.md#111-verification)). A database
created without encryption keeps a 32-bit checksum per page instead.

### 9.3 Key hierarchy

A key-encryption key (KEK) wraps data keys (DEKs). Each DEK is 256
random bits with a version number; the header holds every DEK version
still in use, wrapped by the KEK. Every page and log block names the
DEK version it was sealed with. New writes use the newest DEK.

The KEK comes from one of three sources, chosen when the file is
created and recorded in the header:

| Source | Holder | Header records |
| --- | --- | --- |
| Passphrase | A person or the server's secret store | KDF parameters and salt |
| KMS | An external key management service that wraps and unwraps DEKs | The key's URI and version |
| Host bytes | The embedding program, from a platform keystore | Nothing but the kind |

Opening an encrypted file requires its KEK; the header holds a check
value sealed under each DEK, so a wrong key is reported as
`WrongKey`, distinct from corruption. A passphrase is turned into
the KEK by Argon2id, with the salt and parameters the header records.

### 9.4 Rotation

Rotating the KEK rewraps every DEK under the new KEK and rewrites only
the header. Rotating the DEK adds a new version used by every later
write; pages under older versions are rewritten as they are next
written, and a background pass rewrites the rest, found by the version
each page names. A DEK version may be destroyed only when no page, no
retained log segment and no retained backup uses it; the command is
refused otherwise, naming what still uses it. Key commands are
commands of [catalog.md](catalog.md#91-commands), available over the
server and in process, and need the `configure` grant; `adtb key`
wraps them.

```adt
rotate key kek "kms://vault/adt-app/v3"
rotate key dek
destroy key dek 7
```

```text
refused: backup 2026-10-01 uses dek 7
```

### 9.5 Backups and dumps

Backups copy the file and log as stored, still encrypted
([interop.md §7](interop.md#7-backup-and-point-in-time-restore)). A backup's manifest lists the DEK
versions it uses and their wrapped forms. Restoring requires the KEK
those were wrapped under and every listed DEK version.

A logical dump ([interop.md](interop.md#6-dump-and-restore)) is
plaintext, whether or not the database is encrypted, unless it is
written with `--encrypt-with PATH` (`dump to "path" encrypt key`), which
seals it under a key derived from the passphrase `key`, a `Text`, by
Argon2id with a salt and parameters the dump's manifest records. The
passphrase is normalized to NFC, as any `Text` is, wherever a dump or a
restore is given it, so each spelling of one passphrase is the same key. A
restore of it needs the same passphrase, given as `restore from
"path" to "file" decrypt key`; without it, or with a passphrase for a
plaintext dump or a backup, the restore is refused with `Invalid`
before anything is written. The passphrase is a parameter of the
text, never written in it: a text whose `encrypt` or `decrypt` operand
is anything but a parameter is refused. The `adtb` tool takes no secret
on its command line, where other users of the host can read it: its
`--encrypt-with` and `--decrypt-with` flags name a file holding the
passphrase, or `-` for standard input
([interop.md §6.1](interop.md#61-a-logical-dump)). The names of an encrypted
dump's entries, which name modules, relations, constructors and
bundles, and their sizes stay visible. A plaintext dump's checksums detect only
accidental damage; only an encrypted dump's restore refuses an edit
([interop.md §6.4](interop.md#64-damage-and-edits)). A dump needs `maintain` and `read` on every
relation it dumps; its security section (roles, verifiers, deployment
grants, peer mappings) is written only for a holder of `schema`.

Rulings: security/encrypt/page, security/integrity/aead, security/nonce/random, security/keys/wrapped, security/kek/passphrase, security/kek/kms, security/kek/host, security/backup-crypt/as-stored, spec/dump-key/passphrase, spec/restore-key/decrypt-clause-invalid, security/dump-key-audit/param-only-omitted, spec/cli-secret/file

## 10. Tenancy

### 10.1 A file per tenant

Tenants are isolated by giving each its own database file. Each file
has its own catalog, roles, grants, operator log, bundles, keys,
backups, conflicts and resource accounting, so no tenant can read,
collide with, or slow another through the database. A server serves
many files and a client names its tenant's file at connect
([wire.md](wire.md#1-transports-and-the-server)). Deleting a tenant is
deleting its file and destroying its keys. There is no tenant field,
no tenant key prefix and no row policy.

### 10.2 Fleet operations

A fleet is a directory of tenant files that share one schema history.
In the example the tenants start at version 10. The fleet tool applies one migration to each file and registers one
bundle in each:

```sh
$ adtb migrate --fleet tenants/ 0011
acme   ok     at 11 (c7d2...)
beta   ok     at 11 (c7d2...)
gamma  refused: log differs from 10 (a91c...) at 7
$ adtb register --fleet tenants/ bundles/web.adb
```

Each file is changed in its own transaction; a refusal in one leaves
the others applied. Registration is deployment state in each file's
`catalog::bundles`, not an entry in its log, so registering never makes
tenant logs differ. A file whose version hash equals the target
version's hash is skipped. A file whose log differs from the
migration's predecessor is refused, and so is a file at the target
version under another hash, so the tool may be rerun until every file reports `ok`. Since
a version is identified by its position and the hash of its log
prefix, one bundle pins every tenant whose log is identical up to that
version.

Rulings: security/tenancy/file-each, security/tenancy/fleet/fleet

## 11. Information flow

The engine controls access only. It decides which constructor sets
and fields a query may read and which writes it may make; it does not
label data or track where values go after a query reads them. What a
registered query may pass from what it reads to its result or its
writes is fixed by its text, reviewed with its bundle.

Rulings: security/ifc/none
