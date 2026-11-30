# Reads shfmt's syntax tree (`shfmt -ln bash --to-json`) of one script and
# prints a NUL-separated record for every cargo invocation in it, for every
# script string it hands to another shell, for every program a shell would
# read that the check cannot, and for every word that names something the
# lint-flags check holds:
#
#   C <line> <start>\u001f<word>\u001f<word>…
#                                  a cargo invocation; <start> is the index
#                                  of its cargo word, each word is its flag
#                                  (see `flag`) followed by its text
#   X <line> <start>\u001f<word>…  the same, started by xargs, which adds
#                                  words it reads from stdin
#   S <line> <text>                the operand of a shell's -c style option,
#                                  of eval, `env -S`, watch or hyperfine, or
#                                  a heredoc body or a here-string fed to a
#                                  shell, which the caller parses again; a
#                                  heredoc fed to any other command is data
#   P <line> <reason>              a program the check cannot read: a shell
#                                  reading stdin or a file by `<`, an alias
#   F <line> <p|n><path>           a script file a shell runs or sources
#   W <line> <text>                a word, with marks, braces and commas
#                                  removed, that matches $mention
#   N <line> <text>                a word whose name before `=` an expansion
#                                  or a brace decides
#   \u0001                         the end of one tree's records, so one run
#                                  can read many trees in a row (`jq -j` over
#                                  a stream of trees)
#
# A word is rendered as bash expands it: a literal with its backslash escapes
# removed (outside quotes `\x` is `x`, inside double quotes only `\"`, `\\`,
# `\$`, `` \` `` lose the backslash, and `\<newline>` is dropped in both),
# quotes removed. A part an expansion decides (`$X`, `$(…)`, `$'\x41'`, an
# arithmetic or process substitution) is rendered as `$X` or `$(…)` behind a
# \u001d mark.
#
# A cargo invocation is a command whose word, past any wrapper, is cargo,
# cargo-clippy or clippy-driver by any path, or a dynamic command word (one
# holding an expansion, a brace or text filled in before the shell runs; not
# `$BASH`) when it can become several words (an unquoted expansion, "$@",
# "${a[@]}") or is followed by `clippy` or by another word that is not plain.

# A literal with no backslash is returned as it is: jq compiles the regex on
# every gsub call, and most literals hold none.
def unescape($dq):
  if contains("\\") | not then . else
  gsub("\\\\(?<c>[\\s\\S])";
    if .c == "\n" then ""
    elif ($dq | not) or (.c | IN("\"", "\\", "$", "`")) then .c
    else "\\" + .c end) end;

def part($dq):
  if .Type == "Lit" then (.Value // "") | unescape($dq)
  elif .Type == "SglQuoted" then
    if .Dollar and ((.Value // "") | test("\\\\")) then "\u001d$'" + .Value + "'" else (.Value // "") end
  elif .Type == "DblQuoted" then
    (if .Dollar then "\u001d" else "" end) + ([.Parts[]? | part(true)] | add // "")
  elif .Type == "ParamExp" then "\u001d$" + (.Param.Value // "")
  else "\u001d$(…)" end;

def word: [.Parts[]? | part(false)] | add // "";

# Text GitHub or go-task writes into the script before any shell reads it,
# which can hold any words, quotes included.
def injected: word | test("__github_expression__|\\{\\{");

# A word bash hands on exactly as written: one part that is a literal with no
# escape, brace, glob, or the `%`, `^` and backtick cmd and pwsh read, a
# single-quoted string, or a double-quoted one holding only such a literal;
# never an `@file`, which rustc expands into arguments of its own.
def plain:
  ((.Parts | length) == 1)
  and (.Parts[0]
    | (.Type == "Lit" and ((.Value // "") | test("[\\\\{}*?\\[%^`]") | not))
      or (.Type == "SglQuoted" and (.Dollar | not) and ((.Value // "") | test("[%^`]") | not))
      or (.Type == "DblQuoted" and (.Dollar | not)
        and ([.Parts[]?] | length == 0
          or (length == 1 and .[0].Type == "Lit" and ((.[0].Value // "") | test("[\\\\%^`]") | not)))))
  and (word | startswith("@") | not)
  and (injected | not);

# `p` for a plain word, `t` for a double-quoted word opening with a literal
# `+` (a toolchain however it continues, never a subcommand), `n` otherwise.
def flag($plain):
  if $plain then "p"
  elif (.Parts | length) == 1 and .Parts[0].Type == "DblQuoted" and (.Parts[0].Dollar | not)
    and ((.Parts[0].Parts // [])[0] | .Type == "Lit" and ((.Value // "") | startswith("+"))) then "t"
  else "n" end;

# A word whose text an expansion, a brace expansion or injected text decides;
# quotes and escapes alone leave the rendered word as bash runs it.
def dynamic:
  injected or (word | test("\u001d"))
  or any(.Parts[]?; .Type == "Lit" and ((.Value // "") | test("\\{[^}]*(,|\\.\\.)[^}]*\\}")));

def every_element: .Type == "ParamExp" and (.Param.Value == "@" or .Param.Value == "*" or ((.Index.Parts // [])[0].Value // "" | IN("@", "*")));

# A word that can become several words: an unquoted expansion, or "$@" and
# "${a[@]}" inside quotes.
def unquoted_expansion:
  injected
  or any(.Parts[]?; (.Type != "Lit" and .Type != "SglQuoted" and .Type != "DblQuoted")
    or (.Type == "DblQuoted" and any(.Parts[]?; every_element)));

def bash_param: (.Parts | length) == 1 and (.Parts[0]
  | (.Type == "ParamExp" and .Param.Value == "BASH" and (.Exp == null) and (.Index == null))
    or (.Type == "DblQuoted" and ((.Parts // []) | length) == 1 and .Parts[0].Type == "ParamExp"
      and .Parts[0].Param.Value == "BASH" and (.Parts[0].Exp == null) and (.Parts[0].Index == null)));

# Each regex is tried only on a word holding the text it removes, since jq
# compiles it on every call and most words hold neither.
def base:
  (if contains("/") or contains("\\") then sub("^.*[/\\\\]"; "") else . end)
  | ascii_downcase
  | if contains(".exe") then sub("\\.exe$"; "") else . end;

def script_option: test("^(-[A-Za-z]*[cC][A-Za-z]*|--command|/[cC])$");

def shells: ["bash", "sh", "dash", "zsh", "ksh", "mksh"];

def script_runners: shells + ["pwsh", "powershell", "cmd", "su", "runuser", "flock", "script"];

def cargo_words: ["cargo", "cargo-clippy", "clippy-driver"];

# The command word past wrappers that run their remaining words, with their
# options and NAME=value words.
def command_index($a; $j):
  if $j >= ($a | length) then null
  elif ($a[$j] | base | IN("env", "sudo", "exec", "command", "builtin", "nohup", "nice", "time", "setsid", "stdbuf", "timeout", "doas"))
    or ($a[$j] | startswith("-")) or ($a[$j] | test("^[A-Za-z_][A-Za-z0-9_.-]*="))
  then command_index($a; $j + 1)
  elif $j > 0 and ($a[$j - 1] | base) == "timeout" and ($a[$j] | test("^[0-9.]+[smhd]?$")) then command_index($a; $j + 1)
  else $j end;

# How a shell finds its program past its own options from $j: "c" for a -c
# option, "stdin" for none or -s, else the index of its script operand.
def shell_program($a; $j):
  if $j >= ($a | length) then "stdin"
  elif $a[$j] == "--" then (if $j + 1 < ($a | length) then $j + 1 else "stdin" end)
  elif ($a[$j] | script_option) then "c"
  elif ($a[$j] | IN("--rcfile", "--init-file")) then shell_program($a; $j + 2)
  elif ($a[$j] | test("^[-+][A-Za-z]+$")) then
    if ($a[$j] | test("^-[A-Za-z]*s")) then "stdin"
    elif ($a[$j] | test("[oO]")) then shell_program($a; $j + 2)
    else shell_program($a; $j + 1) end
  elif ($a[$j] | startswith("--")) then shell_program($a; $j + 1)
  else $j end;

def cargo_start($w; $a; $p; $c):
  first(
    range(0; $a | length) as $i
    | if ($a[$i] | base | IN(cargo_words[])) then $i
      elif $i == $c and ($w[$i] | dynamic) and ($w[$i] | bash_param | not)
        and (($w[$i] | unquoted_expansion)
          or any(range($i + 1; $a | length); $a[.] == "clippy" or ($p[.] | not)))
      then $i
      else empty end
  ) // null;

def file_record($l; $w): "F", ($l | tostring), ((if $w | plain then "p" else "n" end) + ($w | word));

# The words a mention is read in: every argument, a prefix NAME=value, a
# declaration's NAME=value, and each redirect's target.
def mention_words:
  (.Cmd.Args[]? | word),
  (.Cmd.Assigns[]? | (.Name.Value // "") + "=" + ((.Value | select(. != null) | word) // "")),
  (.Cmd.Args[]? | select(has("Naked") or has("Name"))
    | if .Name then (.Name.Value // "") + (if .Naked then "" else "=" + ((.Value | select(. != null) | word) // "") end)
      else (.Value | word) end),
  (.Redirs[]? | .Word | select(. != null) | word);

# Every name $mention matches holds one of these words, read case-folded. jq
# compiles a regex on every call, so the long $mention runs only on a word
# holding one of them, or a non-ASCII character, which ascii_downcase leaves
# as it is and the regex's case-insensitive match may fold.
def may_mention:
  ascii_downcase as $d
  | ($d | contains("rust")) or ($d | contains("cargo")) or ($d | contains("clippy"))
    or ($d | contains("path")) or any(explode[]; . > 127);

def mentions($l; $mention):
  mention_words
  | . as $raw
  | (if contains("\u001d") or contains("{") or contains("}") or contains(",") then gsub("[\u001d{},]"; "") else . end) as $text
  | (if ($text | may_mention) and ($text | test($mention; "i")) then "W", ($l | tostring), $text else empty end),
    (($raw | select(contains("=")) | capture("^(?<n>[^=]*)=") | .n) as $name
      | select(($name | test("[\u001d{]")) and ($name | gsub("[\u001d{},$]"; "") | test("^[A-Za-z_][A-Za-z0-9_]*$")))
      | "N", ($l | tostring), ($raw | gsub("\u001d"; "")));

def stmt($mention):
  (.Cmd.Pos.Line // .Pos.Line) as $l
  | if .Cmd.Type != "CallExpr" then mentions($l; $mention) else
  [.Cmd.Args[]?] as $w
  | [$w[] | word] as $a
  | [$w[] | plain] as $p
  | [.Redirs[]? | select(.Op == "<<<" or .Op == "<") | {op: .Op, w: (.Word | word)}] as $in
  | command_index($a; 0) as $c
  | (if $c == null then null elif ($w[$c] | bash_param) then "bash" else ($a[$c] | base) end) as $cb
  | cargo_start($w; $a; $p; $c) as $start
  | (
      (select($start != null)
        | if any($a[0:$start][]; base == "xargs") then "X" else "C" end, ($l | tostring),
          ([($start | tostring)] + [range(0; $a | length) as $i | ($w[$i] | flag($p[$i])) + $a[$i]] | join("\u001f"))),
      (range(1; ($a | length) - 1) as $j
        | select(($a[$j] | script_option) and any($a[0:$j][]; base | IN(script_runners[])))
        | "S", ($l | tostring), $a[$j + 1]),
      (select($cb == "eval" and ($a | length) > $c + 1) | "S", ($l | tostring), ($a[$c + 1:] | join(" "))),
      (select($cb == "watch")
        | "S", ($l | tostring), ([range($c + 1; $a | length) as $k
            | select(($a[$k] | startswith("-") | not) and ($a[$k - 1] | IN("-n", "--interval") | not)) | $a[$k]] | join(" "))),
      (select($cb == "hyperfine")
        | range($c + 1; $a | length) as $k | select($a[$k] | startswith("-") | not) | "S", ($l | tostring), $a[$k]),
      (range(0; $a | length) as $j | select($a[$j] | base == "env")
        | first(range($j + 1; $a | length) as $k
            | if $a[$k] == "-S" or $a[$k] == "--split-string" then ($a[$k + 1] // "")
              elif ($a[$k] | test("^-S.")) then $a[$k][2:]
              elif ($a[$k] | startswith("--split-string=")) then $a[$k][15:]
              else empty end) as $s
        | "S", ($l | tostring), $s),
      (select($cb == "alias" and any($a[$c + 1:][]; test("=")))
        | "P", ($l | tostring), "alias"),
      (select($cb == "source" or $cb == ".") | select(($a | length) > $c + 1) | file_record($l; $w[$c + 1])),
      (select($cb != null and ($cb | IN(shells[])))
        | shell_program($a; $c + 1) as $prog
        | if $prog == "c" then empty
          elif $prog == "stdin" then
            if any($in[]; .op == "<<<") then "S", ($l | tostring), ($in[] | select(.op == "<<<") | .w)
            elif any($in[]; .op == "<") then "P", ($l | tostring), "file"
            elif any(.Redirs[]?; .Hdoc != null) then (.Redirs[] | select(.Hdoc != null) | "S", (.Hdoc.Pos.Line | tostring), (.Hdoc | word))
            else "P", ($l | tostring), "stdin" end
          else file_record($l; $w[$prog]) end),
      mentions($l; $mention)
    ) end;

(.. | objects | select(has("Cmd") and (.Cmd.Type == "CallExpr" or .Cmd.Type == "DeclClause")) | stmt($mention)
| ., "\u0000"),
"\u0001\u0000"
