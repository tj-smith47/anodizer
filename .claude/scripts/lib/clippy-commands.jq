# Reads shfmt's syntax tree (`shfmt -ln bash --to-json`) of one script and
# prints a NUL-separated record for every clippy run in it, for every script
# string it hands to another shell and for every program a shell would read
# that the check cannot:
#
#   C <line> <word>\u001f<word>…   a clippy run, from its cargo, cargo-clippy
#                                  or clippy-driver word to the end
#   X <line> <word>\u001f<word>…   a clippy run started by xargs, which adds
#                                  words it reads from stdin
#   S <line> <text>                the operand of a -c style option, of eval,
#                                  a heredoc body or a here-string fed to a
#                                  shell, which the caller parses again
#   P <line> <reason>              a shell reading its program from a file or
#                                  from stdin
#
# A word is rendered as bash expands it: a literal with its backslash escapes
# removed (outside quotes `\x` is `x`, inside double quotes only `\"`, `\\`,
# `\$`, `` \` `` lose the backslash, and `\<newline>` is dropped in both),
# quotes removed. A part an expansion decides (`$X`, `$(…)`, `$'\x41'`, an
# arithmetic or process substitution) is rendered as `$X` or `$(…)` behind a
# \u001d mark, so the caller can tell the word is not written literally. A
# command word holding a mark is read as a cargo word when `clippy` follows,
# since the expansion decides what runs.

def unescape($dq):
  gsub("\\\\(?<c>[\\s\\S])";
    if .c == "\n" then ""
    elif ($dq | not) or (.c | IN("\"", "\\", "$", "`")) then .c
    else "\\" + .c end);

def part($dq):
  if .Type == "Lit" then .Value | unescape($dq)
  elif .Type == "SglQuoted" then
    if .Dollar and (.Value | test("\\\\")) then "\u001d$'" + .Value + "'" else .Value end
  elif .Type == "DblQuoted" then ([.Parts[]? | part(true)] | add // "")
  elif .Type == "ParamExp" then "\u001d$" + (.Param.Value // "")
  else "\u001d$(…)" end;

def word: [.Parts[]? | part(false)] | add // "";

def base: sub("^.*[/\\\\]"; "") | ascii_downcase | sub("\\.exe$"; "");

def marked: test("\u001d");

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
      elif ($b == "cargo" or ($a[$i] | marked)) and subcommand($a; $i + 1) != null then $i
      else empty end
  ) // null;

def script_option: test("^(-[A-Za-z]*[cC][A-Za-z]*|--command|/[cC])$");

def shells: ["bash", "sh", "dash", "zsh", "ksh", "mksh"];

# The command word past wrappers that run their remaining words, with their
# options and NAME=value words.
def command_index($a; $j):
  if $j >= ($a | length) then null
  elif ($a[$j] | base | IN("env", "sudo", "exec", "command", "builtin", "nohup", "nice", "time", "setsid", "stdbuf", "timeout", "doas"))
    or ($a[$j] | startswith("-")) or ($a[$j] | test("^[A-Za-z_][A-Za-z0-9_]*="))
  then command_index($a; $j + 1)
  elif $j > 0 and ($a[$j - 1] | base) == "timeout" and ($a[$j] | test("^[0-9.]+[smhd]?$")) then command_index($a; $j + 1)
  else $j end;

# How a shell at $i finds its program: "c" for a -c option, "stdin" for none
# or -s, "file" for a script operand.
def shell_program($a; $j):
  if $j >= ($a | length) then "stdin"
  elif $a[$j] == "--" then (if $j + 1 < ($a | length) then "file" else "stdin" end)
  elif ($a[$j] | script_option) then "c"
  elif ($a[$j] | IN("--rcfile", "--init-file")) then shell_program($a; $j + 2)
  elif ($a[$j] | test("^[-+][A-Za-z]+$")) then
    if ($a[$j] | test("^-[A-Za-z]*s")) then "stdin"
    elif ($a[$j] | test("[oO]")) then shell_program($a; $j + 2)
    else shell_program($a; $j + 1) end
  elif ($a[$j] | startswith("--")) then shell_program($a; $j + 1)
  else "file" end;

def stmt:
  (.Cmd.Pos.Line // .Pos.Line) as $l
  | [.Cmd.Args[]? | word] as $a
  | [.Redirs[]? | select(.Op == "<<<" or .Op == "<") | {op: .Op, w: (.Word | word)}] as $in
  | (clippy_start($a)) as $start
  | command_index($a; 0) as $c
  | (
      (select($start != null)
        | if any($a[0:$start][]; base == "xargs") then "X" else "C" end, ($l | tostring), ($a[$start:] | join("\u001f"))),
      (range(0; ($a | length) - 1) as $j | select($a[$j] | script_option) | "S", ($l | tostring), $a[$j + 1]),
      (select($c != null and ($a[$c] | base) == "eval" and ($a | length) > $c + 1) | "S", ($l | tostring), ($a[$c + 1:] | join(" "))),
      (select($c != null and ($a[$c] | base | IN(shells[])) and shell_program($a; $c + 1) == "stdin")
        | if any($in[]; .op == "<<<") then "S", ($l | tostring), ($in[] | select(.op == "<<<") | .w)
          elif any($in[]; .op == "<") then "P", ($l | tostring), "file"
          elif any(.Redirs[]?; .Hdoc != null) then empty
          else "P", ($l | tostring), "stdin" end)
    );

(
  .. | objects | select(has("Cmd") and .Cmd.Type == "CallExpr") | stmt
),
(
  .. | objects | select(has("Hdoc") and .Hdoc != null) | "S", (.Hdoc.Pos.Line | tostring), (.Hdoc | word)
)
| ., "\u0000"
