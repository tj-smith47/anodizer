# Reads shfmt's syntax tree (`shfmt -ln bash --to-json`) of one script and
# prints a NUL-separated record for every clippy run in it and for every
# script string it hands to another shell:
#
#   C <line> <word>\u001f<word>…   a clippy run, from its cargo, cargo-clippy
#                                  or clippy-driver word to the end
#   S <line> <text>                the operand of a -c style option or a
#                                  heredoc body, which the caller parses again
#
# A word is rendered from its literal and quoted parts, a parameter expansion
# as `$NAME` and any other expansion as `$(…)`. A command word that starts
# with an expansion (`"$CARGO" clippy`) is read as a cargo word, since the
# expansion decides what runs.

def part:
  if .Type == "Lit" or .Type == "SglQuoted" then .Value
  elif .Type == "DblQuoted" then ([.Parts[]? | part] | add // "")
  elif .Type == "ParamExp" then "$" + (.Param.Value // "")
  else "$(…)" end;

def word: [.Parts[]? | part] | add // "";

def base: sub("^.*[/\\\\]"; "") | ascii_downcase | sub("\\.exe$"; "");

# The index of `clippy` past cargo's toolchain and global options, from $j.
def subcommand($a; $j):
  if $j >= ($a | length) then null
  elif $a[$j] == "clippy" then $j
  elif ($a[$j] | startswith("+")) then subcommand($a; $j + 1)
  elif ($a[$j] | IN("--config", "-Z", "-C", "--color", "--explain")) then subcommand($a; $j + 2)
  elif ($a[$j] | startswith("-")) then subcommand($a; $j + 1)
  else null end;

def clippy_start($a):
  first(
    range(0; $a | length) as $i
    | ($a[$i] | base) as $b
    | if $b == "cargo-clippy" or $b == "clippy-driver" then $i
      elif ($b == "cargo" or ($a[$i] | startswith("$"))) and subcommand($a; $i + 1) != null then $i
      else empty end
  ) // null;

def script_option: test("^(-[A-Za-z]*[cC][A-Za-z]*|--command|/[cC])$");

(
  .. | objects | select(.Type == "CallExpr") | (.Pos.Line) as $l | [.Args[]? | word] as $a
  | (clippy_start($a) as $i | select($i != null) | "C", ($l | tostring), ($a[$i:] | join("\u001f"))),
    (range(0; ($a | length) - 1) as $j | select($a[$j] | script_option) | "S", ($l | tostring), $a[$j + 1])
),
(
  .. | objects | select(has("Hdoc") and .Hdoc != null) | "S", (.Hdoc.Pos.Line | tostring), (.Hdoc | word)
)
| ., "\u0000"
