# The language crate

- No text keeps a thread past its allowance. Compiling a new text runs under a `limit::Spend`
  sized by its tokens, and each pass charges what it does through `limit::charge` before it does
  it. One unit is one node of a type, a term or a scope that the pass visits or makes: a pass that
  copies a type charges `Ty::nodes` of it, not one. `BASE_SPEND` states the bytes and the
  instructions a unit takes at most; a pass whose unit takes more charges too little.
- What checking a text leaves of its spend goes with it as a `limit::Rest`, which each run of the
  text resumes, so a plan made as the text runs charges it too. Work for the engine or for what is
  stored runs under `limit::uncharged`.
- A loop that goes on until nothing changes charges at each turn. It also ends by a measure of its
  own that rises at each turn, since a stored body is compiled with no spend: `fix_nested` counts
  how often each binder's type widens against `widenings`, `fix_origins` and `Flows` join each turn
  to the one before over a finite set. The lint row `settling_loops` refuses such a loop that
  charges nothing at each turn. Its query names each function whose loop is bounded by what it
  walks, and in its header the forms it does not see.
- A recursion that may visit one term, expression or class again for each path to it charges at
  the one function every visit passes: `Checker::check` and `synth` through `sized`,
  `result_origin`, `Checker::current` and `closed` through `pays_for`, `Normaliser::norm`,
  `Flows::raw`, `ReadSet::occurrences`, and in the planner `Planner::step`. No lint finds one that
  does not. Two searches bound the allocations of a text by its allowance: `front_fuzz` of
  `adtb-testkit`, which bounds the bytes it holds too and names the seed of a text that would never
  end, and `every_chain_of_shared_calls_is_compiled_within_its_spend_or_refused_naming_the_pass` of
  `adtb`. Give a new form that joins, repeats or shares its operands to `Growth` of the first.
- Where the spend runs out inside a function that returns no `Result`, return an answer no later
  step trusts and let the next charge refuse the text: the item or body then fails with that
  refusal whatever else it found.
