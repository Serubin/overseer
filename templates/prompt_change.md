{% match c %}{% when Change::ProveClaims %}## Prove your key claims

For each claim the plan makes about how the code works today, give the proof: a command and
what it prints, or a file and line. Leave out a claim you cannot prove, or mark it as not proven.{% when Change::TestsCanFail %}## Tests that can fail

For each test the plan adds, say what behaviour it checks and how it fails when that behaviour
breaks. A test that still passes with the behaviour broken proves nothing: change it or drop
it.{% when Change::EffortHigh %}{% endmatch %}
