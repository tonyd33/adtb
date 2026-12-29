# The language crate

- No text keeps a thread past its allowance. Compiling a new text runs under a `limit::Spend`
  sized by its tokens, and each pass charges what it does through `limit::charge` before it does
  it. One unit is one node of a type, a term or a scope that the pass visits or makes: a pass that
  visits a type charges `Ty::nodes` of it, not one, and a pass that only copies it
  `Ty::copied_nodes`, since every copy of an anonymous sum shares its constructors. `BASE_SPEND` states the bytes and the
  instructions a unit takes at most; a pass whose unit takes more charges too little.
- A text pays from its `limit::Purse`, made by `parse_new` of
  `crates/adtb/src/api/text.rs` alone, and only for what runs
  within `Purse::pay` or `Account::pay`. All other work charges nothing, so what a database holds
  is compiled free whatever command sets it off, a new command's included. `parse_new` returns a
  `New`, which lends the parsed text only to a pass it charges, and the declarations of a
  registration are read only from the `Paid` that a `Payer` lends: a pass over either that forgets
  to pay does not compile, and a `Payer` that charges nothing is made only of the `HeldText` by
  which `Stored` of `crates/adtb/src/api/bundle.rs` says that the file holds a text. Review alone
  finds a pass that lends one text under the `HeldText` of another, that parses the raw text again,
  as `Catalog::migrate_by` of `crates/adtb/src/catalog/migration.rs` and `recheck` of
  `crates/adtb/src/api/registered/mod.rs` do under the `Account` they take, or that compiles the
  items an ad hoc text lends for its admission. Pay only for a pass over
  what the text states. A pass that goes over the stored schema too, as a migration's checks and
  admissions do, is paid through an `Account` with the same pass over the schema before the text:
  the text pays the difference. A text has one `Account`, which takes its purse and is handed to
  every such pass: another would not credit what the first held. Within a `pay`, `Source::check` and `norm::program` compile a
  stored version and charge nothing; `check_new` and `new_program` charge.
- The plans of a registration the file holds, made again, charge no text, but each callable is
  planned within the whole allowance of the registration's text: past it the calls of that one are
  refused with the limit, and neither the open nor another call is. A registration with no header,
  which no file holds, is planned so too, and where checking it runs out its uses are refused and
  not the open: a migration may have made it dearer than when the program was written.
- What checking an ad hoc text leaves in its purse goes with it, and each run of it plans its own
  terms from a copy.
- A loop that goes on until nothing changes charges at each turn. It also ends by a measure of its
  own that rises at each turn, since a stored body is compiled with no spend: `fix_nested` counts
  how often each binder's type widens against `widenings`, `fix_origins` and `Flows` join each turn
  to the one before over a finite set. The row `settling_loops` of
  `lint/rules.toml` refuses such a loop that
  charges nothing at each turn. Its query names each function whose loop is bounded by what it
  walks, and in its header the forms it does not see.
- A recursion that may visit one term, expression or class again for each path to it charges at
  the one function every visit passes: `Checker::check` and `synth` through `sized`,
  `result_origin`, `Sums::closed`, `Checker::unite`, `Normaliser::norm`,
  `Flows::raw`, `ReadSet::occurrences`, in the planner `Planner::step`
  of `crates/adtb-exec/src/plan/lower/mod.rs`, whose nodes pay for the chains of the program too, and
  in the compiler of the program `Compiler::visit` of `crates/adtb-exec/src/exec/code.rs`. No lint finds one that
  does not. Two searches bound the allocations of a text by its allowance: `front_fuzz` of
  `crates/adtb-testkit/tests/front_fuzz.rs`, which bounds the bytes it holds too and names the seed of a text that would never
  end, and `every_chain_of_shared_calls_is_compiled_within_its_spend_or_refused_naming_the_pass` of
  `crates/adtb/src/tests/sharing.rs`. Give a new form that joins, repeats or shares its operands to `Growth` of
  `crates/adtb-testkit/src/fuzz.rs`, which the first draws.
- An ad hoc statement that may build an anonymous sum is walked twice. `Checker::inferred` walks it
  first in an arena of its own, whose terms may be at a type still being inferred, unites the sums
  its joins unite and drops the arena; the checker that builds the terms then takes each place's
  type from `Sums::found`, which fails where a type still holds a sum being inferred. Such a sum is
  `Ty::Open`, which has no fields to read: `Checker::opened` and `open_fields` take them from its
  class. `in_relation` sets the sums aside while an expression of the schema is checked, whose
  places are of another text. The first walk refuses nothing but a sum that holds itself or is too
  large and a text out of spend: an expression it cannot type is `Ty::unknown`, and the second
  refuses it. The first walk gives an expression a type at least as wide as the second does. A form
  that joins two values so calls `Checker::join` or `beside` in both walks, and what decides a type
  from a term, as `Terms::replaces` does for the row an upsert binds, finds in the first walk where
  each write and value ends. `Checker::holds` fails as an internal error where the type found for a
  place is narrower than the value the second walk puts there and the two have a join, which
  `front_fuzz` and `crates/adtb-testkit/tests/differential/sum_joins.rs` report by the text. A type
  names its sum's class and is written out when the walks are done, so a later join reaches a value
  read before it. Only a constructor the text names and its class has not got yet leaves something
  untyped: the first walk then runs again if the class has gained one since.
- A term translated from a pin holds values of the later version, and a set may hold two that the
  pin knows as one. Only what tells them apart rebuilds them: `Walk::compared` of
  `crates/adtb-lang/src/translate/walk.rs` names the operands a kind compares, groups, orders or
  counts, and `Walk::known` of `crates/adtb-lang/src/translate/walk_known.rs` gives each field the
  pin lacks its fill, never a constant, since a group's key may be stored. A new kind that counts
  or compares is named there. `values_that_differ_in_a_field_the_pin_lacks_are_one_value_to_it` of
  `crates/adtb-testkit/tests/differential/pinned.rs` and the pinned law beside it search for one
  that is not.
- A row a pinned insert is of may replace one its statement deletes, by a cascade included, and then
  keeps its fields the pin lacks. `Walk::value` of `crates/adtb-lang/src/translate/walk_fill.rs` so
  reads the row the snapshot holds at the key, in a transaction that deletes anything; where that row
  is not deleted the insert fails.
- Where the spend runs out inside a function that returns no `Result`, return an answer no later
  step trusts and let the next charge refuse the text: the item or body then fails with that
  refusal whatever else it found.
