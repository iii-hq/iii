// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The side of the VM: the files and the commands that the check runs there.
//! The paths are of the VM: `state` is the folder of the check (validate.py
//! has `/run/.iii-fx`), `root` is the folder of the worker (`/work`).

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::{DATA, OUT, PIDS, STAGE, Tool, V8_STATE, shims};

/// The files to write into the state folder before the worker starts:
/// `(name, content)`. Go and LLVM need none: their additions are in the build.
pub fn vm_files(tool: Tool) -> Vec<(&'static str, &'static str)> {
    match tool {
        Tool::V8 => vec![
            ("coverage-preload.cjs", shims::COVERAGE_PRELOAD),
            ("coverage-summary.cjs", shims::COVERAGE_SUMMARY),
        ],
        Tool::CoveragePy => vec![
            ("coverage_preload.py", shims::PY_COVERAGE_PRELOAD),
            ("coverage_summary.py", shims::PY_COVERAGE_SUMMARY),
        ],
        Tool::GoCover | Tool::Llvm => Vec::new(),
    }
}

/// The command that makes the folders of the coverage under the state folder,
/// after the files of [`vm_files`] and before the worker starts.
pub fn prepare_command(state: &str) -> String {
    format!(
        "mkdir -p {} {}",
        shell_quote(&format!("{state}/{DATA}")),
        shell_quote(&format!("{state}/{PIDS}"))
    )
}

/// The command to run in the VM after the worker's install, or `None`.
///
/// - coverage.py: it installs coverage.py and, only when pip succeeds, a
///   `.pth` file that starts it before the worker when `III_FX_COVERAGE` is
///   set. It fails when pip fails.
/// - LLVM: it adds the `llvm-tools` of the Rust of the build with rustup, and
///   links their folder at `<state>/llvm-tools`, where [`snapshot_command`]
///   runs them. `toolchain`: a channel that rustup installs first (a named
///   channel, such as `stable`); `None`: the default Rust of the VM. It runs
///   with that Rust on `PATH` (`rustup`, `rustc`), and fails when rustup
///   fails or the tools are not there.
pub fn install_command(tool: Tool, state: &str, toolchain: Option<&str>) -> Option<String> {
    match tool {
        Tool::CoveragePy => {
            let pth = shims::PY_COVERAGE_PTH.replace('\'', "'\\''");
            Some(format!(
                "out=$(pip install -q coverage 2>&1); status=$?; \
                 [ -z \"$out\" ] || printf '%s\\n' \"$out\" | tail -2; \
                 [ $status -eq 0 ] && \
                 site=$(python -c \"import sysconfig; print(sysconfig.get_paths()['purelib'])\") && \
                 printf '%s' '{pth}' > \"$site/iii_fx_coverage.pth\""
            ))
        }
        Tool::Llvm => {
            let rustup = match toolchain {
                Some(channel) => format!(
                    "rustup toolchain install {channel} --profile minimal --component llvm-tools || exit $?\n\
                     export RUSTUP_TOOLCHAIN={channel}\n",
                    channel = shell_quote(channel)
                ),
                None => "rustup component add llvm-tools || exit $?\n".to_string(),
            };
            Some(format!(
                r#"{rustup}sysroot=$(rustc --print sysroot) || exit $?
host=$(rustc -vV | sed -n 's/^host: //p')
bin="$sysroot/lib/rustlib/$host/bin"
[ -x "$bin/llvm-profdata" ] && [ -x "$bin/llvm-cov" ] || {{ echo "iii-fx-coverage: no LLVM tools in $bin"; exit 3; }}
ln -sfn "$bin" {link}"#,
                link = shell_quote(&format!("{state}/{LLVM_TOOLS}"))
            ))
        }
        Tool::V8 | Tool::GoCover => None,
    }
}

/// The link to the LLVM tools folder, under the state folder.
const LLVM_TOOLS: &str = "llvm-tools";
/// The LLVM profile of every good raw profile since the start, under the
/// state folder.
const LLVM_TOTAL: &str = "coverage-total.profdata";

/// The env of the worker's start command, over the env of the worker.
pub fn start_env(tool: Tool, state: &str, root: &str) -> Vec<(String, String)> {
    let mut env = vec![(
        "III_FX_COVERAGE_PIDS".to_string(),
        format!("{state}/{PIDS}"),
    )];
    let mut add = |key: &str, value: String| env.push((key.to_string(), value));
    match tool {
        Tool::V8 => {
            add("NODE_V8_COVERAGE", format!("{state}/{DATA}"));
            add(
                "NODE_OPTIONS",
                format!(
                    "--require {}",
                    node_quote(&format!("{state}/coverage-preload.cjs"))
                ),
            );
        }
        Tool::CoveragePy => {
            add("III_FX_COVERAGE", format!("{state}/coverage_preload.py"));
            add("III_FX_COVERAGE_STATE", state.to_string());
            add("III_FX_COVERAGE_ROOT", root.to_string());
            // It keeps the lines of each context.
            add("COVERAGE_CORE", "ctrace".to_string());
        }
        Tool::GoCover => add("GOCOVERDIR", format!("{state}/{DATA}")),
        Tool::Llvm => add(
            "LLVM_PROFILE_FILE",
            format!("{state}/{DATA}/worker.profraw"),
        ),
    }
    env
}

/// The first words of the line that a [`snapshot_command`] prints, on stderr,
/// when it fails. It then exits with 3.
pub const FAILED: &str = "iii-fx-coverage: snapshot failed";

/// The most bytes that one [`read_command`] should read. Its base64 (683 KiB)
/// stays under the 1 MiB cap of the stdout of an exec in the sandbox.
pub const READ_CHUNK: u64 = 512 * 1024;

/// A file of coverage data that a good snapshot left in the VM: the summary
/// JSON of V8 or coverage.py (`<seq>.json`), or the raw data of Go or LLVM
/// (`<seq>.tar.gz`). It stays until a [`confirm_command`] removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Archive {
    /// Its number. Each good snapshot takes the next one.
    pub seq: u64,
    /// Its path in the VM.
    pub path: String,
    /// Its size in bytes.
    pub size: u64,
    /// The sha256 of its bytes, in lowercase hex.
    pub sha256: String,
}

/// What a good [`snapshot_command`] prints on its last line: each archive in
/// the VM, oldest first. An archive that no host took is in each later
/// manifest again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub archives: Vec<Archive>,
}

/// The shell script, in the VM, for one snapshot.
///
/// It sends SIGUSR2 to each live pid in the pids folder, and waits up to 5 s
/// for its `<pid>.ack`. The snapshot fails, with no change to the data, when a
/// worker process writes `<pid>.fail` (it could not write its data, and keeps
/// it for the next snapshot), when the wait times out, or when the signal of
/// an earlier snapshot that timed out is still pending: a process gets no
/// second signal before it answers the first one.
///
/// Then it writes the next archive in `<state>/coverage-out`:
///
/// - V8, coverage.py: the summary writes its JSON to the archive (a temp file,
///   then a rename), and only then commits its state. A summary that stopped
///   between the two finishes the commit at its next start; one that stopped
///   before the rename drops its output, and reads the same data again.
/// - Go, LLVM: it moves the raw files into the stage folder `<seq>`. A file
///   that a worker writes after the move stays for the next snapshot. A stage
///   folder in an archive is never read again: the snapshot fails when it
///   cannot mark it, and the next one marks it. The files of a stage folder
///   without an archive (a failure, or a snapshot that stopped) go into the
///   next archive.
/// - Go: the archive is the tar.gz of the stage folder.
/// - LLVM: the tools of the install ([`install_command`]) read the raw
///   profiles of the stage folder, and the archive is a tar.gz of
///   `last.json` and `total.json`, the `llvm-cov export` of `program` (the
///   worker's binary) with the profiles of this snapshot and of every
///   snapshot since the start, and `notes`. Each raw profile is merged alone
///   first: one that `llvm-profdata` rejects is left out, with a line in
///   `notes`. With no good raw profile, the archive has `notes` only. A tool
///   that does not start or that a signal stops, or a failed merge or export
///   of the good ones, fails the snapshot: the raw profiles stay for the
///   next one. The total since the start is kept in the state folder when
///   the archive is out (the next snapshot keeps it when this one stopped
///   before). After a [`mark_command`], `after.json` has the raw profiles
///   that are not from before it.
///
/// Last, it prints the [`Manifest`] of every archive there
/// ([`read_manifest`]).
pub fn snapshot_command(tool: Tool, state: &str, root: &str, program: Option<&str>) -> String {
    signal_and_wait(state) + &archive_command(tool, state, root, program)
}

/// The shell script, in the VM, that ends a part of a step: the next snapshot gives the lines that
/// ran after it apart too ([`crate::HostCoverage::after`]). Its output is for
/// [`crate::HostCoverage::mark`].
///
/// It is a snapshot whose archive waits in the VM. For LLVM it only keeps the raw profiles apart:
/// the count of a line can be the difference of two counters. A function that blocks its thread has
/// one of them in each part, and its `else` counts as run in the first one. So the `last` of the
/// next snapshot comes from the raw profiles of both parts.
pub fn mark_command(tool: Tool, state: &str, root: &str, program: Option<&str>) -> String {
    if tool != Tool::Llvm {
        return snapshot_command(tool, state, root, program);
    }
    let data = shell_quote(&format!("{state}/{DATA}"));
    signal_and_wait(state)
        + &format!(
            r#"n=0
for f in {data}/*.profraw; do
  case "$f" in */{BEFORE}*) continue;; esac
  [ -f "$f" ] || continue
  while [ -e {data}/{BEFORE}$n.profraw ]; do n=$((n+1)); done
  mv "$f" {data}/{BEFORE}$n.profraw || {{ echo "{FAILED}: cannot keep $f" >&2; exit 3; }}
done
"#
        )
}

/// LLVM: the first part of the name of a raw profile that is from before the last mark.
const BEFORE: &str = "before-mark-";

/// Sends the signal to each process of the worker, and waits until its counters are on disk.
fn signal_and_wait(state: &str) -> String {
    let pids = shell_quote(&format!("{state}/{PIDS}"));
    format!(
        r#"pids={pids}
failed=''
waiting=''
for p in $(ls "$pids" | grep -E '^[0-9]+$'); do
  kill -0 $p 2>/dev/null || continue
  # A process that ended, and that its parent did not wait for, gives no answer.
  grep -q '^State:.*Z' "/proc/$p/status" 2>/dev/null && continue
  if [ -f "$pids/$p.pending" ] && [ ! -f "$pids/$p.ack" ] && [ ! -f "$pids/$p.fail" ]; then
    failed="$failed; $p: the signal of an earlier snapshot is still pending"; continue
  fi
  rm -f "$pids/$p.ack" "$pids/$p.fail"; : > "$pids/$p.pending"
  kill -USR2 $p 2>/dev/null || {{ rm -f "$pids/$p.pending"; continue; }}
  waiting="$waiting $p"
done
for p in $waiting; do
  i=0; while [ ! -f "$pids/$p.ack" ] && [ ! -f "$pids/$p.fail" ] && [ $i -lt 100 ]; do sleep 0.05; i=$((i+1)); done
  if [ -f "$pids/$p.fail" ]; then
    failed="$failed; $p: $(head -c 200 "$pids/$p.fail" | tr '
' ' ')"; rm -f "$pids/$p.pending"
  elif [ -f "$pids/$p.ack" ]; then
    rm -f "$pids/$p.pending"
  else
    failed="$failed; $p: no answer in 5 s"
  fi
done
if [ -n "$failed" ]; then echo "{FAILED}: ${{failed#; }}" >&2; exit 3; fi
"#
    )
}

/// The summary of Node ran out of memory: it reads each file that Node ran.
const V8_HEAP: &str = "the V8 summary failed: it ran out of memory. Node ran a file that is too \
     large to read, for example a bundle with an inline source map. Start the worker from its \
     source in the check";

/// No process of the worker is the Python with coverage.py.
const NO_PYTHON: &str = "no process of the worker is the `python` of the image, and the check has the \
     coverage of that Python only: not of a venv, and not of `uv run`. Install the packages with \
     `scripts.install: pip install -r requirements.txt`, and start the worker with `if [ -f \
     .venv/bin/activate ]; then . .venv/bin/activate; fi; python main.py`, which takes the venv of \
     the host when it is there";

fn archive_command(tool: Tool, state: &str, root: &str, program: Option<&str>) -> String {
    let q = |text: String| shell_quote(&text);
    let pack = match tool {
        // The summary writes its archive, then commits its state.
        Tool::V8 => format!(
            "err=$(node {} {} {} {} \"$out/$seq.json\" 2>&1); rc=$?\n\
             [ -z \"$err\" ] || printf '%s\\n' \"$err\" >&2\n\
             case $rc:$err in 0:*) ;; 134:*heap*) fail \"{V8_HEAP}\";; \
             *) fail \"the V8 summary failed\";; esac\n",
            q(format!("{state}/coverage-summary.cjs")),
            q(format!("{state}/{DATA}")),
            q(root.to_string()),
            q(format!("{state}/{V8_STATE}")),
        ),
        Tool::CoveragePy => format!(
            r#"python {} {state} {} "$out/$seq.json" || {{
set -- {state}/coverage.data.*
[ -e "$1" ] || fail '{NO_PYTHON}'
fail "the coverage.py summary failed"
}}
"#,
            q(format!("{state}/coverage_summary.py")),
            q(root.to_string()),
            state = q(state.to_string()),
        ),
        Tool::GoCover | Tool::Llvm => {
            // LLVM: the total of a snapshot whose archive is out, kept before
            // its stage folder is marked.
            let keep = match tool {
                Tool::Llvm => {
                    "    [ ! -e \"$stages/$d/total.profdata\" ] || mv \"$stages/$d/total.profdata\" \"$total\" \
                     || fail \"cannot keep the total of $stages/$d\"\n"
                }
                _ => "",
            };
            let (head, pack, archived) = match tool {
                Tool::Llvm => (
                    format!(
                        "tools={}\nprogram={}\ntotal={}\n",
                        q(format!("{state}/{LLVM_TOOLS}")),
                        q(program.unwrap_or_default().to_string()),
                        q(format!("{state}/{LLVM_TOTAL}")),
                    ),
                    LLVM_PACK.replace("BEFORE", BEFORE),
                    r#"[ ! -e "$stage/total.profdata" ] || mv "$stage/total.profdata" "$total" || fail "cannot keep the total of $stage"
"#,
                ),
                _ => (String::new(), GO_PACK.to_string(), ""),
            };
            format!(
                r#"data={data}
stages={stages}
stage="$stages/$seq"
tmp="$out/$seq.tmp"
{head}# Moves the raw files of a folder into the stage folder. Only a snapshot
# writes there: a name in use takes the number of the folder of the file.
take() {{
  for f in "$1"/covcounters.* "$1"/*.profraw; do
    [ -f "$f" ] || continue
    n=${{f##*/}}
    [ -e "$stage/$n" ] && n="${{1##*/}}.$n"
    mv "$f" "$stage/$n" || return 1
  done
}}
mkdir -p "$stage" || fail "cannot make $stage"
# The raw files that are there now go into the archive. A file that a worker
# writes from now on stays in the data folder, for the next snapshot.
take "$data" || fail "cannot move the raw files of $data"
# The stage folder of a snapshot that failed or stopped: when its archive is
# out, it is marked; else its files go into this archive too.
names=$(ls "$stages") || fail "cannot list $stages"
for d in $(printf '%s\n' "$names" | grep -E '^[0-9]+$' | sort -n); do
  [ "$d" = "$seq" ] && continue
  if [ -e "$out/$d.tar.gz" ]; then
{keep}    mv "$stages/$d" "$stages/$d.published" || fail "cannot mark $stages/$d as archived"
  else
    take "$stages/$d" || fail "cannot move the raw files of $stages/$d"
    rm -rf "$stages/$d" 2>/dev/null
  fi
done
rm -rf "$stages"/*.published 2>/dev/null
{pack}{{ (cd "$packed" && tar -czf "$tmp" .) 2>/dev/null && tar -tzf "$tmp" > /dev/null 2>&1 && mv "$tmp" "$out/$seq.tar.gz"; }} || {{ rm -f "$tmp"; fail "cannot archive $data"; }}
# The archive is out: no snapshot reads the stage folder again. When it
# cannot be marked, the snapshot fails, and the next one marks it.
{archived}mv "$stage" "$stage.published" || fail "cannot mark $stage as archived"
rm -rf "$stage.published" 2>/dev/null
"#,
                data = q(format!("{state}/{DATA}")),
                stages = q(format!("{state}/{STAGE}")),
            )
        }
    };
    // The JSON string of the path of each archive, but its file name and its
    // closing quote.
    let prefix = serde_json::to_string(&format!("{state}/{OUT}/")).unwrap_or_default();
    let prefix = shell_quote(prefix.strip_suffix('"').unwrap_or_default());
    format!(
        r#"fail() {{ echo "{FAILED}: $1" >&2; exit 3; }}
out={out}
mkdir -p "$out" || fail "cannot make $out"
# No number yet starts at 1; an empty or bad number fails, so no number is used twice.
if [ -e "$out/seq" ]; then last=$(cat "$out/seq") || fail "cannot read $out/seq"; else last=0; fi
case "$last" in ''|*[!0-9]*) fail "bad number in $out/seq";; esac
seq=$((last + 1))
# A temp file, then a rename: a write that stops leaves the last number.
{{ echo $seq > "$out/seq.tmp" && mv "$out/seq.tmp" "$out/seq"; }} || fail "cannot write $out/seq"
{pack}list=''
prefix={prefix}
for f in $(ls "$out" | grep -E '^[0-9]+\.(json|tar\.gz)$' | sort -n); do
  # From stdin: sha256sum puts a `\` before the sum of a name with a `\`.
  size=$(wc -c < "$out/$f") && sum=$(sha256sum < "$out/$f") || fail "cannot read $out/$f"
  item=$(printf '{{"seq":%s,"path":%s%s","size":%s,"sha256":"%s"}}' "${{f%%.*}}" "$prefix" "$f" $size "${{sum%% *}}")
  list="$list${{list:+,}}$item"
done
printf '{{"archives":[%s]}}\n' "$list""#,
        out = q(format!("{state}/{OUT}")),
    )
}

/// The Go part of a raw snapshot: the folder to archive is the stage folder,
/// with the meta-data files.
const GO_PACK: &str = r#"# Go: the meta-data files, which the worker writes once, at its start.
for f in "$data"/covmeta.*; do
  [ -f "$f" ] || continue
  cp "$f" "$stage/" || fail "cannot copy $f"
done
packed="$stage"
"#;

/// The LLVM part of a raw snapshot: the exports of the raw profiles of the
/// stage folder, in `$stage/pack`.
const LLVM_PACK: &str = r#"packed="$stage/pack"
rm -rf "$packed"; mkdir -p "$packed" || fail "cannot make $packed"
: > "$packed/notes" || fail "cannot write $packed/notes"
[ -x "$tools/llvm-profdata" ] && [ -x "$tools/llvm-cov" ] || fail "no LLVM tools in $tools"
# The start of the stderr of the last tool, on one line.
why() { tr '\n' ' ' < "$stage/tool.err" | head -c 200; }
# Each raw profile alone first. One that llvm-profdata rejects is left out,
# with a note: every later total would fail with it.
set --; marked=''
for raw in "$stage"/*.profraw; do
  [ -f "$raw" ] || continue
  "$tools/llvm-profdata" merge -sparse "$raw" -o "$raw.profdata" 2> "$stage/tool.err"
  status=$?
  if [ $status -eq 0 ]; then
    set -- "$@" "$raw"
    case "${raw##*/}" in *BEFORE*) marked=1;; esac
  elif [ $status -eq 126 ] || [ $status -eq 127 ] || [ $status -gt 128 ]; then
    fail "llvm-profdata did not run ($status): $(why)"
  else
    printf 'its raw profile %s is left out: llvm-profdata merge failed: %s\n' "${raw##*/}" "$(why)" >> "$packed/notes" \
      || fail "cannot write $packed/notes"
  fi
done
if [ $# -gt 0 ]; then
  [ -f "$program" ] || fail "no program $program to export"
  # last: the good raw profiles of this snapshot; total: with the total since the start.
  if [ $# -eq 1 ]; then
    mv "$1.profdata" "$stage/last.profdata" || fail "cannot move $1.profdata"
  else
    "$tools/llvm-profdata" merge -sparse "$@" -o "$stage/last.profdata" 2> "$stage/tool.err" \
      || fail "llvm-profdata merge failed: $(why)"
  fi
  if [ -e "$total" ]; then
    "$tools/llvm-profdata" merge -sparse "$total" "$stage/last.profdata" -o "$stage/total.profdata" 2> "$stage/tool.err" \
      || fail "llvm-profdata merge of the total failed: $(why)"
  else
    cp "$stage/last.profdata" "$stage/total.profdata" || fail "cannot copy $stage/last.profdata"
  fi
  for part in last total; do
    "$tools/llvm-cov" export -format=text -instr-profile="$stage/$part.profdata" "$program" > "$packed/$part.json" 2> "$stage/tool.err" \
      || fail "llvm-cov export failed: $(why)"
  done
fi
# after: the good raw profiles that are not from before the last mark. With none, it has no export.
if [ -n "$marked" ]; then
  for raw; do
    shift
    case "${raw##*/}" in *BEFORE*) ;; *) set -- "$@" "$raw";; esac
  done
  if [ $# -gt 0 ]; then
    "$tools/llvm-profdata" merge -sparse "$@" -o "$stage/after.profdata" 2> "$stage/tool.err" \
      || fail "llvm-profdata merge failed: $(why)"
    "$tools/llvm-cov" export -format=text -instr-profile="$stage/after.profdata" "$program" > "$packed/after.json" 2> "$stage/tool.err" \
      || fail "llvm-cov export failed: $(why)"
  fi
fi
"#;

/// `text` in single quotes, for sh.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `text` as one word of `NODE_OPTIONS`: in double quotes, where `\` escapes
/// the next character.
fn node_quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The failure line of the output of a [`snapshot_command`], when it failed.
pub fn snapshot_failure(output: &str) -> Option<&str> {
    output
        .lines()
        .find(|line| line.starts_with(FAILED))
        .map(str::trim_end)
}

/// The manifest of the output of a [`snapshot_command`]: its last line that
/// starts with `{"archives":`. `None` when the snapshot failed
/// ([`snapshot_failure`]) or printed no manifest.
pub fn read_manifest(output: &str) -> Option<Manifest> {
    if snapshot_failure(output).is_some() {
        return None;
    }
    let line = output
        .lines()
        .rev()
        .find(|line| line.starts_with("{\"archives\":"))?;
    serde_json::from_str(line).ok()
}

/// The command that prints, as base64 on one line, the bytes of the file
/// `path` from `offset`, `len` of them at most. It fails with exit 3 when the
/// file is not there.
pub fn read_command(path: &str, offset: u64, len: u64) -> String {
    let quoted = shell_quote(path);
    format!(
        "f={quoted}\n\
         [ -f \"$f\" ] || {{ echo \"iii-fx-coverage: read failed: no file $f\" >&2; exit 3; }}\n\
         tail -c +{} \"$f\" | head -c {len} | base64 -w0",
        offset + 1
    )
}

/// The [`read_command`]s that read an archive in parts of `chunk` bytes, in
/// order. The bytes of an archive are the decoded outputs, one after the other.
pub fn read_commands(archive: &Archive, chunk: u64) -> Vec<String> {
    let chunk = chunk.max(1);
    (0..archive.size.div_ceil(chunk))
        .map(|n| read_command(&archive.path, n * chunk, chunk))
        .collect()
}

/// The bytes that a [`read_command`] printed, or `None` when its output is not
/// base64.
pub fn decode_read(output: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(output.trim())
        .ok()
}

/// The command that removes every archive up to `seq` from the VM: the ones
/// that the host took ([`crate::HostCoverage::taken`]).
pub fn confirm_command(state: &str, seq: u64) -> String {
    format!(
        r#"out={}
status=0
for f in $(ls "$out" 2>/dev/null | grep -E '^[0-9]+\.(json|tar\.gz)$'); do
  if [ "${{f%%.*}}" -le {seq} ]; then rm -f "$out/$f" || status=1; fi
done
exit $status"#,
        shell_quote(&format!("{state}/{OUT}"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::test_tools::{Tools, common, script};

    const STATE: &str = "/run/.iii-fx";

    fn env(tool: Tool) -> Vec<(String, String)> {
        start_env(tool, STATE, "/work")
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn start_env_per_tool() {
        assert_eq!(
            env(Tool::V8),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("NODE_V8_COVERAGE", "/run/.iii-fx/coverage"),
                (
                    "NODE_OPTIONS",
                    "--require \"/run/.iii-fx/coverage-preload.cjs\""
                ),
            ])
        );
        assert_eq!(
            env(Tool::CoveragePy),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("III_FX_COVERAGE", "/run/.iii-fx/coverage_preload.py"),
                ("III_FX_COVERAGE_STATE", "/run/.iii-fx"),
                ("III_FX_COVERAGE_ROOT", "/work"),
                ("COVERAGE_CORE", "ctrace"),
            ])
        );
        assert_eq!(
            env(Tool::GoCover),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("GOCOVERDIR", "/run/.iii-fx/coverage"),
            ])
        );
        assert_eq!(
            env(Tool::Llvm),
            pairs(&[
                ("III_FX_COVERAGE_PIDS", "/run/.iii-fx/coverage-pids"),
                ("LLVM_PROFILE_FILE", "/run/.iii-fx/coverage/worker.profraw"),
            ])
        );
    }

    #[test]
    fn vm_files_per_tool() {
        let names = |tool| vm_files(tool).iter().map(|(n, _)| *n).collect::<Vec<_>>();
        assert_eq!(
            names(Tool::V8),
            ["coverage-preload.cjs", "coverage-summary.cjs"]
        );
        assert_eq!(
            names(Tool::CoveragePy),
            ["coverage_preload.py", "coverage_summary.py"]
        );
        assert!(vm_files(Tool::GoCover).is_empty() && vm_files(Tool::Llvm).is_empty());
        assert!(vm_files(Tool::V8)[0].1.contains("v8.takeCoverage()"));
    }

    #[test]
    fn install_command_is_for_coverage_py_and_llvm() {
        for tool in [Tool::V8, Tool::GoCover] {
            assert_eq!(install_command(tool, STATE, None), None);
        }
        let llvm = install_command(Tool::Llvm, STATE, None).unwrap();
        assert!(
            llvm.starts_with("rustup component add llvm-tools || exit $?\n"),
            "{llvm}"
        );
        assert!(
            llvm.ends_with("ln -sfn \"$bin\" '/run/.iii-fx/llvm-tools'"),
            "{llvm}"
        );
        let named = install_command(Tool::Llvm, STATE, Some("nightly-2026-12-01")).unwrap();
        assert!(
            named.starts_with(
                "rustup toolchain install 'nightly-2026-12-01' --profile minimal \
                 --component llvm-tools || exit $?\nexport RUSTUP_TOOLCHAIN='nightly-2026-12-01'\n"
            ),
            "{named}"
        );
        let command = install_command(Tool::CoveragePy, STATE, None).unwrap();
        assert!(command.starts_with("out=$(pip install -q coverage 2>&1); status=$?;"));
        assert!(command.ends_with(
            "printf '%s' 'import os; exec(open(os.environ['\\''III_FX_COVERAGE'\\'']).read(), \
             {'\\''__name__'\\'': '\\''iii_fx_coverage'\\''}) \
             if os.environ.get('\\''III_FX_COVERAGE'\\'') else None\n' > \"$site/iii_fx_coverage.pth\""
        ));
    }

    /// Runs the install command with a fake pip and python on PATH.
    #[cfg(unix)]
    fn install_with_pip(exit: u8) -> (bool, String, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let site = dir.path().join("site");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&site).unwrap();
        script(
            &bin.join("pip"),
            &format!("echo 'ERROR: pip says {exit}'\nexit {exit}\n"),
        );
        script(&bin.join("python"), &format!("echo {}\n", site.display()));
        let command = install_command(Tool::CoveragePy, STATE, None).unwrap();
        let (code, out, _) = run_sh_with(&command, Some(&bin));
        let pth = std::fs::read_to_string(site.join("iii_fx_coverage.pth")).ok();
        (code == Some(0), out, pth)
    }

    #[cfg(unix)]
    #[test]
    fn install_command_fails_and_writes_no_pth_when_pip_fails() {
        let (ok, output, pth) = install_with_pip(1);
        assert!(!ok, "the install succeeded: {output}");
        assert!(output.contains("ERROR: pip says 1"), "{output}");
        assert_eq!(pth, None);
        let (ok, _, pth) = install_with_pip(0);
        assert!(ok);
        assert_eq!(pth.as_deref(), Some(shims::PY_COVERAGE_PTH));
    }

    /// No data: no process of the worker is the Python with coverage.py.
    #[cfg(unix)]
    #[test]
    fn a_worker_in_another_python_is_told_which_start_has_the_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let (state, bin) = (dir.path().join("sta te"), dir.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let state_text = state.display().to_string();
        assert_eq!(run_sh(&prepare_command(&state_text)).0, Some(0));
        script(&bin.join("python"), "exit 1");
        let failure = || {
            let command = snapshot_command(Tool::CoveragePy, &state_text, "/work", None);
            let (code, _, err) = run_sh_with(&command, Some(&bin));
            assert_eq!(code, Some(3), "{err}");
            snapshot_failure(&err).expect("a failure").to_string()
        };
        assert_eq!(failure(), format!("{FAILED}: {NO_PYTHON}"));
        std::fs::write(state.join("coverage.data.vm.7.x"), "").unwrap();
        assert_eq!(
            failure(),
            format!("{FAILED}: the coverage.py summary failed")
        );
    }

    #[test]
    fn prepare_command_makes_both_folders() {
        assert_eq!(
            prepare_command(STATE),
            "mkdir -p '/run/.iii-fx/coverage' '/run/.iii-fx/coverage-pids'"
        );
    }

    #[test]
    fn snapshot_command_signals_waits_then_summarizes() {
        let command = |tool| snapshot_command(tool, STATE, "/work", Some("/work/w"));
        for tool in [Tool::V8, Tool::CoveragePy, Tool::GoCover, Tool::Llvm] {
            let text = command(tool);
            assert!(
                text.starts_with("pids='/run/.iii-fx/coverage-pids'\n"),
                "{text}"
            );
            assert!(text.contains("kill -USR2 $p"), "{text}");
            assert!(
                text.contains(
                    "echo \"iii-fx-coverage: snapshot failed: ${failed#; }\" >&2; exit 3"
                )
            );
        }
        assert!(command(Tool::V8).contains(
            "node '/run/.iii-fx/coverage-summary.cjs' '/run/.iii-fx/coverage' '/work' \
             '/run/.iii-fx/coverage-state.json' \"$out/$seq.json\""
        ));
        assert!(command(Tool::CoveragePy).contains(
            "python '/run/.iii-fx/coverage_summary.py' '/run/.iii-fx' '/work' \"$out/$seq.json\""
        ));
        for tool in [Tool::GoCover, Tool::Llvm] {
            assert!(command(tool).contains("data='/run/.iii-fx/coverage'\n"));
            assert!(command(tool).contains("prefix='\"/run/.iii-fx/coverage-out/'\n"));
        }
        let llvm = command(Tool::Llvm);
        assert!(
            llvm.contains(
                "tools='/run/.iii-fx/llvm-tools'\nprogram='/work/w'\n\
                 total='/run/.iii-fx/coverage-total.profdata'\n"
            ),
            "{llvm}"
        );
        assert!(!command(Tool::GoCover).contains("llvm"));
        for tool in [Tool::V8, Tool::CoveragePy, Tool::GoCover, Tool::Llvm] {
            assert!(command(tool).ends_with("printf '{\"archives\":[%s]}\\n' \"$list\""));
        }
    }

    /// A worker process in sh: it writes its pid file, and runs `on_usr2` on SIGUSR2.
    #[cfg(unix)]
    struct FakeWorker(std::process::Child, #[allow(dead_code)] Tools);

    #[cfg(unix)]
    impl FakeWorker {
        fn start(pids: &std::path::Path, on_usr2: &str) -> Self {
            let tools = Tools::new();
            let child = tools
                .command("/bin/sh", None)
                .arg("-c")
                .arg(format!(
                    "trap '{on_usr2}' USR2\n: > {}/$$\nwhile :; do sleep 0.05; done\n",
                    pids.display()
                ))
                .spawn()
                .unwrap();
            let pid = pids.join(child.id().to_string());
            for _ in 0..100 {
                if pid.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(pid.exists(), "the fake worker did not start");
            FakeWorker(child, tools)
        }

        fn file(&self, pids: &std::path::Path, end: &str) -> std::path::PathBuf {
            pids.join(format!("{}{end}", self.0.id()))
        }
    }

    #[cfg(unix)]
    impl Drop for FakeWorker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A state folder with the raw data of a Go worker: its meta and counters files.
    #[cfg(unix)]
    fn go_state() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        run_sh(&prepare_command(&state.display().to_string()));
        let data = state.join(DATA);
        std::fs::write(data.join("covmeta.x"), "meta").unwrap();
        std::fs::write(data.join("covcounters.x"), "counters").unwrap();
        (dir, state.join(PIDS), data)
    }

    #[cfg(unix)]
    fn run_sh(text: &str) -> (Option<i32>, String, String) {
        run_sh_with(text, None)
    }

    /// Runs `text` with the stubs of `bin`, when given, and the common tools:
    /// no other program is on PATH.
    #[cfg(unix)]
    fn run_sh_with(text: &str, bin: Option<&std::path::Path>) -> (Option<i32>, String, String) {
        let tools = Tools::new();
        let mut command = tools.command("/bin/sh", bin);
        let out = command.arg("-c").arg(text).output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    #[cfg(unix)]
    fn go_snapshot(pids: &std::path::Path) -> (Option<i32>, String, String) {
        go_snapshot_with(pids, None)
    }

    #[cfg(unix)]
    fn go_snapshot_with(
        pids: &std::path::Path,
        bin: Option<&std::path::Path>,
    ) -> (Option<i32>, String, String) {
        let state = pids.parent().unwrap().display().to_string();
        run_sh_with(&snapshot_command(Tool::GoCover, &state, "/work", None), bin)
    }

    /// A good Go snapshot: the files of its newest archive, `(name, text)`.
    #[cfg(unix)]
    fn newest_files(
        pids: &std::path::Path,
        bin: Option<&std::path::Path>,
    ) -> Vec<(String, String)> {
        let (code, out, err) = go_snapshot_with(pids, bin);
        assert_eq!(code, Some(0), "{err}");
        let manifest = read_manifest(&out).unwrap_or_else(|| panic!("{out}"));
        let mut files = files_of(&std::fs::read(&manifest.archives.last().unwrap().path).unwrap());
        files.retain(|(name, _)| name != "./");
        files.sort();
        files
    }

    fn file(name: &str, text: &str) -> (String, String) {
        (format!("./{name}"), text.to_string())
    }

    /// A worker writes a counters file while tar reads the stage folder: the
    /// file stays in the data folder, and the next archive has it.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_keeps_a_file_written_while_it_archives() {
        let (dir, pids, data) = go_state();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        script(
            &bin.join("tar"),
            &format!(
                "case \"$1\" in -czf) echo late > {}/covcounters.late;; esac\nexec {} \"$@\"\n",
                data.display(),
                common("tar").display()
            ),
        );
        let first = newest_files(&pids, Some(&bin));
        assert_eq!(
            first,
            [file("covcounters.x", "counters"), file("covmeta.x", "meta")]
        );
        assert!(data.join("covcounters.late").exists());
        let second = newest_files(&pids, None);
        assert_eq!(
            second,
            [
                file("covcounters.late", "late\n"),
                file("covmeta.x", "meta")
            ]
        );
    }

    /// The stage folder of an archive cannot be removed: no later snapshot
    /// reads its files again.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_reads_a_stage_folder_once() {
        let (dir, pids, data) = go_state();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        script(
            &bin.join("rm"),
            &format!(
                "case \"$*\" in *.published*) echo 'rm: busy' >&2; exit 1;; esac\nexec {} \"$@\"\n",
                common("rm").display()
            ),
        );
        let first = newest_files(&pids, Some(&bin));
        assert!(
            first.contains(&file("covcounters.x", "counters")),
            "{first:?}"
        );
        let stages = dir.path().join(STAGE);
        assert!(stages.join("1.published/covcounters.x").exists());
        std::fs::write(data.join("covcounters.y"), "more").unwrap();
        let second = newest_files(&pids, Some(&bin));
        assert_eq!(
            second,
            [file("covcounters.y", "more"), file("covmeta.x", "meta")]
        );
    }

    /// A snapshot stopped after its archive was out, before it removed its
    /// stage folder: the next snapshot does not read the folder again.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_reads_no_stage_folder_whose_archive_is_out() {
        let (dir, pids, data) = go_state();
        let first = newest_files(&pids, None);
        assert!(
            first.contains(&file("covcounters.x", "counters")),
            "{first:?}"
        );
        let stopped = dir.path().join(STAGE).join("1");
        std::fs::create_dir_all(&stopped).unwrap();
        std::fs::write(stopped.join("covcounters.x"), "counters").unwrap();
        std::fs::write(data.join("covcounters.y"), "more").unwrap();
        let second = newest_files(&pids, None);
        assert_eq!(
            second,
            [file("covcounters.y", "more"), file("covmeta.x", "meta")]
        );
        assert!(!stopped.exists());
        assert!(!dir.path().join(STAGE).join("1.published").exists());
    }

    /// A snapshot stopped after it moved the raw files into its stage folder:
    /// the next snapshot has them. A raw profile with the name of a newer one
    /// takes the number of its stage folder.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_takes_the_files_of_a_stopped_snapshot() {
        let (dir, pids, data) = go_state();
        let stopped = dir.path().join(STAGE).join("7");
        std::fs::create_dir_all(&stopped).unwrap();
        std::fs::write(stopped.join("worker.profraw"), "old").unwrap();
        std::fs::write(stopped.join("covcounters.z"), "z").unwrap();
        std::fs::write(stopped.join("covmeta.x"), "meta").unwrap();
        std::fs::write(data.join("worker.profraw"), "new").unwrap();
        let files = newest_files(&pids, None);
        assert_eq!(
            files,
            [
                file("7.worker.profraw", "old"),
                file("covcounters.x", "counters"),
                file("covcounters.z", "z"),
                file("covmeta.x", "meta"),
                file("worker.profraw", "new"),
            ]
        );
        assert!(!stopped.exists());
    }

    /// The manifest has each path as a JSON string: a state folder with a
    /// backslash.
    #[cfg(unix)]
    #[test]
    fn snapshot_manifest_paths_are_json_strings() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("a\\b");
        std::fs::create_dir_all(state.join(DATA)).unwrap();
        std::fs::create_dir_all(state.join(PIDS)).unwrap();
        std::fs::write(state.join(DATA).join("covcounters.x"), "c").unwrap();
        let (code, out, err) = go_snapshot(&state.join(PIDS));
        assert_eq!(code, Some(0), "{err}");
        let manifest = read_manifest(&out).unwrap_or_else(|| panic!("{out}"));
        let archive = &manifest.archives[0];
        assert_eq!(archive.path, format!("{}/{OUT}/1.tar.gz", state.display()));
        let bytes = std::fs::read(&archive.path).unwrap();
        use sha2::Digest;
        assert_eq!(
            archive.sha256,
            format!("{:x}", sha2::Sha256::digest(&bytes))
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_fails_on_a_timeout_and_on_a_pending_signal_then_recovers() {
        let (dir, pids, data) = go_state();
        let block = dir.path().join("block");
        std::fs::write(&block, "").unwrap();
        let worker = FakeWorker::start(
            &pids,
            &format!(
                "[ -f {} ] || : > {}/$$.ack",
                block.display(),
                pids.display()
            ),
        );
        // A blocked worker: no answer, so no summary and no change to the data.
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(
            err.contains("snapshot failed") && err.contains("no answer in 5 s"),
            "{err}"
        );
        assert_eq!(out, "");
        assert!(data.join("covcounters.x").exists());
        assert_eq!(
            snapshot_failure(&err).map(|l| l.contains("no answer")),
            Some(true)
        );
        // Its signal is still pending: no second signal, and a failure at once.
        let started = std::time::Instant::now();
        let (code, _, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3));
        assert!(err.contains("still pending"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(data.join("covcounters.x").exists());
        // The late answer comes: the next snapshot signals again, and has the data.
        std::fs::remove_file(&block).unwrap();
        std::fs::write(worker.file(&pids, ".ack"), "").unwrap();
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(0), "{err}");
        assert!(!out.is_empty() && snapshot_failure(&err).is_none());
        assert!(!data.join("covcounters.x").exists());
        assert!(data.join("covmeta.x").exists());
        assert!(!worker.file(&pids, ".pending").exists());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_fails_when_a_worker_could_not_write_its_data() {
        let (_dir, pids, data) = go_state();
        let worker = FakeWorker::start(
            &pids,
            &format!("echo disk full > {}/$$.fail", pids.display()),
        );
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(
            err.contains(&format!("{}: disk full", worker.0.id())),
            "{err}"
        );
        assert_eq!(out, "");
        assert!(data.join("covcounters.x").exists());
        assert!(!worker.file(&pids, ".pending").exists());
    }

    #[cfg(unix)]
    #[test]
    fn raw_snapshot_keeps_the_data_when_tar_fails() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, pids, data) = go_state();
        let unreadable = data.join("covcounters.y");
        std::fs::write(&unreadable, "counters").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&unreadable).is_ok() {
            // root reads any file: no tar failure to see.
            return;
        }
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot archive"), "{err}");
        assert_eq!(out, "");
        // The raw files stay in the stage folder.
        let stage = pids.parent().unwrap().join(STAGE).join("1");
        assert!(stage.join("covcounters.x").exists() && stage.join("covcounters.y").exists());
        let out_dir = pids.parent().unwrap().join(OUT);
        assert_eq!(names(&out_dir), ["seq"], "no archive and no temp file");
        std::fs::set_permissions(
            stage.join("covcounters.y"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        // The next snapshot has them.
        let files = newest_files(&pids, None);
        assert_eq!(
            files,
            [
                file("covcounters.x", "counters"),
                file("covcounters.y", "counters"),
                file("covmeta.x", "meta"),
            ]
        );
        assert!(!stage.exists());
    }

    /// The names in a folder, sorted.
    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A fake `tool` in `bin`: it runs `text`, then the real tool.
    #[cfg(unix)]
    fn wrap(bin: &std::path::Path, tool: &str, text: &str) {
        std::fs::create_dir_all(bin).unwrap();
        script(
            &bin.join(tool),
            &format!("{text}\nexec {} \"$@\"\n", common(tool).display()),
        );
    }

    /// The stage folder of an archive cannot be marked: the snapshot fails
    /// and keeps the archive. The next snapshot marks the folder, lists both
    /// archives, and does not read the folder again.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_fails_until_it_marks_its_stage_folder() {
        let (dir, pids, data) = go_state();
        let bin = dir.path().join("bin");
        wrap(&bin, "mv", r#"case "$2" in *.published) exit 1;; esac"#);
        let (code, out, err) = go_snapshot_with(&pids, Some(&bin));
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot mark"), "{err}");
        assert_eq!(out, "");
        assert_eq!(names(&dir.path().join(OUT)), ["1.tar.gz", "seq"]);
        assert!(dir.path().join(STAGE).join("1").exists());
        std::fs::write(data.join("covcounters.y"), "more").unwrap();
        // The next snapshot cannot mark it either: it fails, and lists nothing.
        let (code, out, err) = go_snapshot_with(&pids, Some(&bin));
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot mark"), "{err}");
        assert_eq!(out, "");
        let (code, out, err) = go_snapshot(&pids);
        assert_eq!(code, Some(0), "{err}");
        let manifest = read_manifest(&out).unwrap_or_else(|| panic!("{out}"));
        let seqs: Vec<u64> = manifest.archives.iter().map(|a| a.seq).collect();
        assert_eq!(seqs, [1, 3]);
        let mut second = files_of(&std::fs::read(&manifest.archives[1].path).unwrap());
        second.retain(|(name, _)| name != "./");
        second.sort();
        assert_eq!(
            second,
            [file("covcounters.y", "more"), file("covmeta.x", "meta")]
        );
        assert_eq!(names(&dir.path().join(STAGE)), Vec::<String>::new());
    }

    /// A worker writes a raw file while a snapshot takes the files of an old
    /// stage folder: its file stays in the data folder.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_never_replaces_a_file_that_a_worker_writes() {
        let (dir, pids, data) = go_state();
        let stopped = dir.path().join(STAGE).join("7");
        std::fs::create_dir_all(&stopped).unwrap();
        std::fs::write(stopped.join("worker.profraw"), "old").unwrap();
        let bin = dir.path().join("bin");
        let done = dir.path().join("done");
        wrap(
            &bin,
            "mv",
            &format!(
                "case \"$1\" in */7/*) [ -e {done} ] || {{ echo late > {data}/worker.profraw; : > {done}; }};; esac",
                done = done.display(),
                data = data.display()
            ),
        );
        let files = newest_files(&pids, Some(&bin));
        assert!(done.exists());
        assert_eq!(
            files,
            [
                file("covcounters.x", "counters"),
                file("covmeta.x", "meta"),
                file("worker.profraw", "old"),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(data.join("worker.profraw")).unwrap(),
            "late\n"
        );
        let files = newest_files(&pids, None);
        assert_eq!(
            files,
            [file("covmeta.x", "meta"), file("worker.profraw", "late\n")]
        );
    }

    /// Go: a meta-data file cannot be copied: the snapshot fails, and the
    /// next one has the counters. LLVM has no meta-data file to copy.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_fails_when_it_cannot_copy_a_meta_data_file() {
        let (dir, pids, data) = go_state();
        let bin = dir.path().join("bin");
        wrap(&bin, "cp", "exit 1");
        let (code, out, err) = go_snapshot_with(&pids, Some(&bin));
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot copy"), "{err}");
        assert_eq!(names(&dir.path().join(OUT)), ["seq"]);
        let files = newest_files(&pids, None);
        assert_eq!(
            files,
            [file("covcounters.x", "counters"), file("covmeta.x", "meta")]
        );

        std::fs::remove_file(data.join("covmeta.x")).unwrap();
        std::fs::write(data.join("worker.profraw"), "raw").unwrap();
        let files = newest_files(&pids, Some(&bin));
        assert_eq!(files, [file("worker.profraw", "raw")]);
    }

    /// A folder name with a space, quotes, `$` and `\`.
    const ODD: &str = "st ate 'q\" $x \\y";

    /// A Go snapshot and a confirm in a state folder with an odd name.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_in_an_odd_state_folder() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(ODD);
        let text = state.display().to_string();
        let (code, _, err) = run_sh(&prepare_command(&text));
        assert_eq!(code, Some(0), "{err}");
        std::fs::write(state.join(DATA).join("covcounters.x"), "c").unwrap();
        let (code, out, err) = run_sh(&snapshot_command(Tool::GoCover, &text, "/work", None));
        assert_eq!(code, Some(0), "{err}");
        let manifest = read_manifest(&out).unwrap_or_else(|| panic!("{out}"));
        let path = std::path::Path::new(&manifest.archives[0].path);
        assert!(path.exists() && path.starts_with(&state), "{path:?}");
        assert_eq!(run_sh(&confirm_command(&text, 1)).0, Some(0));
        assert!(!path.exists());
    }

    /// The stage folders cannot be listed: the snapshot fails, with no manifest.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_fails_when_it_cannot_list_its_stage_folders() {
        let (dir, pids, _) = go_state();
        let bin = dir.path().join("bin");
        wrap(
            &bin,
            "ls",
            &format!(r#"case "$1" in *{STAGE}) exit 2;; esac"#),
        );
        let (code, out, err) = go_snapshot_with(&pids, Some(&bin));
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot list"), "{err}");
        assert_eq!(out, "");
    }

    /// The number of a snapshot is written with a rename: when the rename
    /// fails, the last number stays, and the snapshot fails.
    #[cfg(unix)]
    #[test]
    fn snapshot_writes_its_number_with_a_rename() {
        let (dir, pids, data) = go_state();
        let seq = dir.path().join(OUT).join("seq");
        assert_eq!(go_snapshot(&pids).0, Some(0));
        assert_eq!(std::fs::read_to_string(&seq).unwrap(), "1\n");
        let bin = dir.path().join("bin");
        wrap(&bin, "mv", r#"case "$2" in */seq) exit 1;; esac"#);
        std::fs::write(data.join("covcounters.y"), "more").unwrap();
        let (code, out, err) = go_snapshot_with(&pids, Some(&bin));
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot write"), "{err}");
        assert_eq!(std::fs::read_to_string(&seq).unwrap(), "1\n");
        let files = newest_files(&pids, None);
        assert_eq!(
            files,
            [file("covcounters.y", "more"), file("covmeta.x", "meta")]
        );
        assert_eq!(std::fs::read_to_string(&seq).unwrap(), "2\n");
    }

    /// An empty or bad snapshot number fails the snapshot and stays as it
    /// is: the next number is never one that the host may have taken.
    #[cfg(unix)]
    #[test]
    fn snapshot_fails_on_an_empty_number() {
        let (dir, pids, _data) = go_state();
        let seq = dir.path().join(OUT).join("seq");
        std::fs::create_dir_all(seq.parent().unwrap()).unwrap();
        for bad in ["", "x\n"] {
            std::fs::write(&seq, bad).unwrap();
            let (code, out, err) = go_snapshot_with(&pids, None);
            assert_eq!(code, Some(3), "{out}{err}");
            assert!(err.contains("bad number"), "{err}");
            assert_eq!(std::fs::read_to_string(&seq).unwrap(), bad);
        }
    }

    /// The summaries get their paths as words: a state folder with an odd
    /// name, and a root with a space.
    #[cfg(unix)]
    #[test]
    fn summary_paths_with_a_space_are_words() {
        let dir = tempfile::tempdir().unwrap();
        let (state, root) = (dir.path().join(ODD), dir.path().join("ro ot"));
        let bin = dir.path().join("bin");
        let (code, _, err) = run_sh(&prepare_command(&state.display().to_string()));
        assert_eq!(code, Some(0), "{err}");
        assert!(state.join(PIDS).is_dir() && state.join(DATA).is_dir());
        std::fs::create_dir_all(&bin).unwrap();
        // Each fake writes its words, one a line, into its last word: the archive.
        for tool in ["node", "python"] {
            script(
                &bin.join(tool),
                r#"for a; do last=$a; done; printf '%s\n' "$@" > "$last""#,
            );
        }
        let (state_text, root_text) = (state.display().to_string(), root.display().to_string());
        for (tool, words) in [
            (
                Tool::V8,
                vec![
                    format!("{state_text}/coverage-summary.cjs"),
                    format!("{state_text}/{DATA}"),
                    root_text.clone(),
                    format!("{state_text}/{V8_STATE}"),
                ],
            ),
            (
                Tool::CoveragePy,
                vec![
                    format!("{state_text}/coverage_summary.py"),
                    state_text.clone(),
                    root_text.clone(),
                ],
            ),
        ] {
            let (code, out, err) = run_sh_with(
                &snapshot_command(tool, &state_text, &root_text, None),
                Some(&bin),
            );
            assert_eq!(code, Some(0), "{tool}: {err}");
            let manifest = read_manifest(&out).unwrap_or_else(|| panic!("{out}"));
            let archive = manifest.archives.last().unwrap();
            let text = std::fs::read_to_string(&archive.path).unwrap();
            let mut expected = words.join("\n");
            expected.push_str(&format!("\n{}\n", archive.path));
            assert_eq!(text, expected, "{tool}");
        }
    }

    /// A summary that ran out of memory says so; each other failure keeps its text.
    #[cfg(unix)]
    #[test]
    fn a_v8_summary_out_of_memory_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (state, bin) = (dir.path().join("state"), dir.path().join("bin"));
        let state = state.display().to_string();
        let (code, _, err) = run_sh(&prepare_command(&state));
        assert_eq!(code, Some(0), "{err}");
        std::fs::create_dir_all(&bin).unwrap();
        for (node, why) in [
            (
                "echo 'FATAL ERROR: JavaScript heap out of memory' >&2; exit 134",
                V8_HEAP,
            ),
            ("echo 'Aborted' >&2; exit 134", "the V8 summary failed"),
            ("echo 'no heap here' >&2; exit 1", "the V8 summary failed"),
        ] {
            script(&bin.join("node"), node);
            let (code, _, err) = run_sh_with(
                &snapshot_command(Tool::V8, &state, "/work", None),
                Some(&bin),
            );
            assert_eq!(code, Some(3), "{node}: {err}");
            assert_eq!(snapshot_failure(&err), Some(&*format!("{FAILED}: {why}")));
        }
    }

    /// The tar.gz of the archive, as `(name, text)` of its files.
    #[cfg(unix)]
    fn files_of(bytes: &[u8]) -> Vec<(String, String)> {
        use std::io::Read;
        let mut files = Vec::new();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(bytes));
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            let name = entry.path().unwrap().display().to_string();
            let mut text = String::new();
            entry.read_to_string(&mut text).unwrap();
            files.push((name, text));
        }
        files
    }

    /// The raw data goes into an archive that stays until a confirm; each
    /// manifest lists every archive there, and a read in parts gives its bytes.
    #[cfg(unix)]
    #[test]
    fn raw_snapshot_keeps_its_archive_until_a_confirm() {
        use sha2::Digest;
        let (dir, pids, data) = go_state();
        let state = dir.path().display().to_string();
        let manifest = || {
            let (code, out, err) = go_snapshot(&pids);
            assert_eq!(code, Some(0), "{err}");
            read_manifest(&out).unwrap_or_else(|| panic!("{out}"))
        };
        let first = manifest();
        assert_eq!(first.archives.len(), 1);
        let archive = &first.archives[0];
        assert_eq!(archive.seq, 1);
        assert_eq!(archive.path, format!("{state}/{OUT}/1.tar.gz"));
        let bytes = std::fs::read(&archive.path).unwrap();
        assert_eq!(archive.size, bytes.len() as u64);
        assert_eq!(
            archive.sha256,
            format!("{:x}", sha2::Sha256::digest(&bytes))
        );
        assert!(
            files_of(&bytes).contains(&("./covcounters.x".to_string(), "counters".to_string()))
        );
        assert!(!data.join("covcounters.x").exists());
        assert!(data.join("covmeta.x").exists());
        // A read in parts of 100 bytes.
        let commands = read_commands(archive, 100);
        assert_eq!(commands.len() as u64, archive.size.div_ceil(100));
        let mut read = Vec::new();
        for command in &commands {
            let (code, out, err) = run_sh(command);
            assert_eq!(code, Some(0), "{err}");
            assert!(out.len() <= 136, "{out}");
            read.extend(decode_read(&out).unwrap());
        }
        assert_eq!(read, bytes);
        // Not confirmed: the next manifest has it too.
        std::fs::write(data.join("covcounters.y"), "more").unwrap();
        let second = manifest();
        let seqs = |m: &Manifest| m.archives.iter().map(|a| a.seq).collect::<Vec<_>>();
        assert_eq!(seqs(&second), [1, 2]);
        assert_eq!(second.archives[0], first.archives[0]);
        assert_eq!(run_sh(&confirm_command(&state, 1)).0, Some(0));
        assert!(!std::path::Path::new(&archive.path).exists());
        assert_eq!(seqs(&manifest()), [2, 3]);
        assert_eq!(run_sh(&confirm_command(&state, 3)).0, Some(0));
        assert_eq!(seqs(&manifest()), [4]);
        // A read of an archive that is gone fails.
        let (code, out, err) = run_sh(&read_command(&archive.path, 0, 10));
        assert_eq!(code, Some(3), "{out}");
        assert!(err.contains("no file"), "{err}");
    }

    #[test]
    fn read_commands_cover_the_archive_in_order() {
        let archive = Archive {
            seq: 1,
            path: "/s/it's.tar.gz".to_string(),
            size: 250,
            sha256: String::new(),
        };
        let commands = read_commands(&archive, 100);
        assert_eq!(commands.len(), 3);
        assert!(
            commands[0].starts_with("f='/s/it'\\''s.tar.gz'\n"),
            "{}",
            commands[0]
        );
        assert!(commands[0].ends_with("tail -c +1 \"$f\" | head -c 100 | base64 -w0"));
        assert!(commands[2].ends_with("tail -c +201 \"$f\" | head -c 100 | base64 -w0"));
        let empty = Archive { size: 0, ..archive };
        assert!(read_commands(&empty, 100).is_empty());
        assert_eq!(decode_read("aGk=\n"), Some(b"hi".to_vec()));
        assert_eq!(decode_read("not base64!"), None);
    }

    #[test]
    fn read_manifest_takes_the_last_manifest_line() {
        let json =
            r#"{"archives":[{"seq":2,"path":"/s/coverage-out/2.json","size":5,"sha256":"ab"}]}"#;
        let manifest = read_manifest(&format!("a warning\n{json}\n")).unwrap();
        assert_eq!(manifest.archives[0].seq, 2);
        assert_eq!(manifest.archives[0].path, "/s/coverage-out/2.json");
        assert_eq!(read_manifest(""), None);
        assert_eq!(read_manifest("node: not found\n"), None);
        assert_eq!(read_manifest(r#"{"archives":[{"seq":1}]}"#), None);
        assert_eq!(
            read_manifest(&format!("{json}\nTraceback")).map(|m| m.archives.len()),
            Some(1)
        );
        let failed = format!("{FAILED}: 12: no answer in 5 s\n{json}");
        assert_eq!(read_manifest(&failed), None);
        assert_eq!(
            snapshot_failure(&failed),
            Some("iii-fx-coverage: snapshot failed: 12: no answer in 5 s")
        );
        assert_eq!(snapshot_failure(json), None);
    }

    /// A fake `llvm-profdata merge -sparse <in>... -o <out>`: its output has
    /// the lines of its inputs, in order; an input that says `bad` is rejected.
    #[cfg(unix)]
    const FAKE_PROFDATA: &str = r#"[ "$1 $2" = "merge -sparse" ] || { echo "not a merge: $*" >&2; exit 2; }
shift 2
out=''; prev=''
for a; do [ "$prev" = -o ] && out=$a; prev=$a; done
for a; do
  [ "$a" = -o ] && break
  if [ "$(cat "$a")" = bad ]; then printf '%s: malformed\ndata\n' "$a" >&2; exit 1; fi
done
{ for a; do [ "$a" = -o ] && break; cat "$a"; done; } > "$out"
"#;

    /// A fake `llvm-cov export -format=text -instr-profile=<p> <program>`: the
    /// lines of the profile and the program, as JSON.
    #[cfg(unix)]
    const FAKE_COV: &str = r#"for a; do case $a in -instr-profile=*) p=${a#-instr-profile=};; esac; program=$a; done
printf '{"profile":"%s","program":"%s"}\n' "$(tr '\n' ' ' < "$p")" "$program"
"#;

    /// A state folder for a Rust worker, with fake LLVM tools in
    /// `llvm-tools` and a program: the state, its pids and data folders.
    #[cfg(unix)]
    fn llvm_state() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_path_buf();
        run_sh(&prepare_command(&state.display().to_string()));
        let tools = state.join(LLVM_TOOLS);
        std::fs::create_dir_all(&tools).unwrap();
        script(&tools.join("llvm-profdata"), FAKE_PROFDATA);
        script(&tools.join("llvm-cov"), FAKE_COV);
        std::fs::write(state.join("program"), "elf").unwrap();
        (dir, state.join(PIDS), state.join(DATA))
    }

    #[cfg(unix)]
    fn llvm_snapshot_with(
        pids: &std::path::Path,
        bin: Option<&std::path::Path>,
    ) -> (Option<i32>, String, String) {
        let state = pids.parent().unwrap().display().to_string();
        let program = format!("{state}/program");
        run_sh_with(
            &snapshot_command(Tool::Llvm, &state, "/work", Some(&program)),
            bin,
        )
    }

    /// A good LLVM snapshot: the files of its newest archive, `(name, text)`.
    #[cfg(unix)]
    fn newest_llvm(pids: &std::path::Path, bin: Option<&std::path::Path>) -> Vec<(String, String)> {
        let (code, out, err) = llvm_snapshot_with(pids, bin);
        assert_eq!(code, Some(0), "{err}");
        let manifest = read_manifest(&out).unwrap_or_else(|| panic!("{out}"));
        let mut files = files_of(&std::fs::read(&manifest.archives.last().unwrap().path).unwrap());
        files.retain(|(name, _)| name != "./");
        files.sort();
        files
    }

    /// The export of the fake llvm-cov for a profile with `lines`.
    #[cfg(unix)]
    fn export_of(pids: &std::path::Path, lines: &str) -> String {
        let program = pids.parent().unwrap().join("program");
        format!(
            "{{\"profile\":\"{lines}\",\"program\":\"{}\"}}\n",
            program.display()
        )
    }

    /// The archive of a Rust snapshot: the export of its raw profiles
    /// (`last`) and of every good raw profile since the start (`total`), and
    /// the notes. A raw profile that llvm-profdata rejects is left out with a
    /// note; with no good one, the archive has the notes only. The raw
    /// profiles of a stopped snapshot are in the next one.
    #[cfg(unix)]
    #[test]
    fn llvm_snapshot_exports_last_and_total_and_notes_a_rejected_raw() {
        let (dir, pids, data) = llvm_state();
        std::fs::write(data.join("worker.profraw"), "1\n").unwrap();
        assert_eq!(
            newest_llvm(&pids, None),
            [
                ("./last.json".to_string(), export_of(&pids, "1 ")),
                ("./notes".to_string(), String::new()),
                ("./total.json".to_string(), export_of(&pids, "1 ")),
            ]
        );
        std::fs::write(data.join("worker.profraw"), "bad").unwrap();
        let files = newest_llvm(&pids, None);
        assert_eq!(files.len(), 1, "{files:?}");
        let (name, notes) = &files[0];
        assert_eq!(name, "./notes");
        assert!(
            notes.starts_with(
                "its raw profile worker.profraw is left out: llvm-profdata merge failed: "
            ),
            "{notes}"
        );
        assert!(notes.contains(": malformed data "), "{notes}");
        assert_eq!(notes.lines().count(), 1, "{notes}");
        // A stopped snapshot left a raw profile, and a bad one: the good ones
        // are merged, in the order of their names.
        let stopped = dir.path().join(STAGE).join("7");
        std::fs::create_dir_all(&stopped).unwrap();
        std::fs::write(stopped.join("worker.profraw"), "3a\n").unwrap();
        std::fs::write(stopped.join("other.profraw"), "bad").unwrap();
        std::fs::write(data.join("worker.profraw"), "3b\n").unwrap();
        let files = newest_llvm(&pids, None);
        assert_eq!(
            files[0],
            ("./last.json".to_string(), export_of(&pids, "3a 3b "))
        );
        assert_eq!(
            files[2],
            ("./total.json".to_string(), export_of(&pids, "1 3a 3b "))
        );
        assert!(
            files[1]
                .1
                .starts_with("its raw profile other.profraw is left out"),
            "{files:?}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LLVM_TOTAL)).unwrap(),
            "1\n3a\n3b\n"
        );
        assert_eq!(names(&dir.path().join(STAGE)), Vec::<String>::new());
    }

    /// A snapshot stops after its archive is out, before it keeps its total:
    /// the next snapshot keeps it, and its total has each raw profile once.
    #[cfg(unix)]
    #[test]
    fn llvm_total_is_kept_once_when_a_snapshot_stops_after_its_archive() {
        let (dir, pids, data) = llvm_state();
        std::fs::write(data.join("worker.profraw"), "1\n").unwrap();
        newest_llvm(&pids, None);
        let bin = dir.path().join("bin");
        wrap(
            &bin,
            "mv",
            r#"case "$1" in */total.profdata) exit 1;; esac"#,
        );
        std::fs::write(data.join("worker.profraw"), "2\n").unwrap();
        let (code, out, err) = llvm_snapshot_with(&pids, Some(&bin));
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("cannot keep the total"), "{err}");
        assert!(dir.path().join(OUT).join("2.tar.gz").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LLVM_TOTAL)).unwrap(),
            "1\n"
        );
        std::fs::write(data.join("worker.profraw"), "3\n").unwrap();
        let (code, out, err) = llvm_snapshot_with(&pids, None);
        assert_eq!(code, Some(0), "{err}");
        let manifest = read_manifest(&out).unwrap();
        let seqs: Vec<u64> = manifest.archives.iter().map(|a| a.seq).collect();
        assert_eq!(seqs, [1, 2, 3]);
        let mut second = files_of(&std::fs::read(&manifest.archives[1].path).unwrap());
        second.retain(|(name, _)| name == "./total.json");
        assert_eq!(second[0].1, export_of(&pids, "1 2 "));
        let third = files_of(&std::fs::read(&manifest.archives[2].path).unwrap());
        assert!(
            third.contains(&("./last.json".to_string(), export_of(&pids, "3 "))),
            "{third:?}"
        );
        assert!(
            third.contains(&("./total.json".to_string(), export_of(&pids, "1 2 3 "))),
            "{third:?}"
        );
        assert_eq!(names(&dir.path().join(STAGE)), Vec::<String>::new());
    }

    /// The archive after a mark has one more export: the raw profiles that are not from before it. A
    /// failed snapshot, or a second mark, changes nothing of it.
    #[cfg(unix)]
    #[test]
    fn llvm_snapshot_after_a_mark_has_the_later_raws_apart() {
        let (dir, pids, data) = llvm_state();
        let state = dir.path().display().to_string();
        let raw = |text: &str| std::fs::write(data.join("worker.profraw"), text).unwrap();
        let mark = || {
            let (code, _, err) = run_sh(&mark_command(Tool::Llvm, &state, "/work", None));
            assert_eq!(code, Some(0), "{err}");
        };
        let after = |files: Vec<(String, String)>| -> Vec<String> {
            let names = ["./after.json", "./last.json", "./total.json"];
            let text = |name: &str| files.iter().find(|(of, _)| of == name);
            let texts =
                names.map(|name| text(name).map_or(String::new(), |(_, text)| text.clone()));
            texts.to_vec()
        };
        let export = |lines: &str| export_of(&pids, lines);
        raw("1\n");
        mark();
        raw("2\n");
        assert_eq!(
            after(newest_llvm(&pids, None)),
            [export("2 "), export("1 2 "), export("1 2 ")]
        );
        // With no mark since then.
        raw("3\n");
        assert_eq!(
            after(newest_llvm(&pids, None)),
            [String::new(), export("3 "), export("1 2 3 ")]
        );
        // Two marks, and a snapshot that fails.
        for text in ["4\n", "5\n"] {
            raw(text);
            mark();
        }
        raw("6\n");
        let cov = dir.path().join(LLVM_TOOLS).join("llvm-cov");
        script(&cov, "exit 1\n");
        assert_eq!(llvm_snapshot_with(&pids, None).0, Some(3));
        script(&cov, FAKE_COV);
        raw("7\n");
        let [after_marks, last, _] = after(newest_llvm(&pids, None)).try_into().unwrap();
        assert_eq!((after_marks, last), (export("6 7 "), export("6 4 5 7 ")));
        // Nothing ran after it, for what the check knows.
        raw("8\n");
        mark();
        assert_eq!(
            after(newest_llvm(&pids, None))[..2],
            [String::new(), export("8 ")]
        );
    }

    /// The mark of the other tools is a snapshot whose archive waits: the count of a line is one
    /// counter there.
    #[test]
    fn the_mark_of_the_other_tools_is_a_snapshot() {
        for tool in [Tool::V8, Tool::CoveragePy, Tool::GoCover] {
            let snapshot = snapshot_command(tool, STATE, "/work", None);
            assert_eq!(mark_command(tool, STATE, "/work", None), snapshot);
        }
        let mark = mark_command(Tool::Llvm, STATE, "/work", Some("/work/w"));
        assert!(
            !mark.contains("llvm-cov") && mark.contains("kill -USR2 $p"),
            "{mark}"
        );
    }

    /// A failed export fails the snapshot, with no archive and no change to
    /// the total: the next snapshot has the raw profile in its `last`.
    #[cfg(unix)]
    #[test]
    fn llvm_snapshot_keeps_the_raws_when_the_export_fails() {
        let (dir, pids, data) = llvm_state();
        let cov = dir.path().join(LLVM_TOOLS).join("llvm-cov");
        script(&cov, "echo 'llvm-cov: bad binary' >&2\nexit 1\n");
        std::fs::write(data.join("worker.profraw"), "1\n").unwrap();
        let (code, out, err) = llvm_snapshot_with(&pids, None);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(
            err.contains("llvm-cov export failed: llvm-cov: bad binary"),
            "{err}"
        );
        assert_eq!(names(&dir.path().join(OUT)), ["seq"]);
        assert!(!dir.path().join(LLVM_TOTAL).exists());
        script(&cov, FAKE_COV);
        std::fs::write(data.join("worker.profraw"), "2\n").unwrap();
        let files = newest_llvm(&pids, None);
        assert_eq!(
            files[0],
            ("./last.json".to_string(), export_of(&pids, "1 2 "))
        );
        assert_eq!(
            files[2],
            ("./total.json".to_string(), export_of(&pids, "1 2 "))
        );
    }

    /// No LLVM tools, or a tool that a signal stops: the snapshot fails, and
    /// the raw profile is in the next good one.
    #[cfg(unix)]
    #[test]
    fn llvm_snapshot_fails_when_its_tools_do_not_run() {
        let (dir, pids, data) = llvm_state();
        let tools = dir.path().join(LLVM_TOOLS);
        let away = dir.path().join("tools.away");
        std::fs::rename(&tools, &away).unwrap();
        std::fs::write(data.join("worker.profraw"), "1\n").unwrap();
        let (code, out, err) = llvm_snapshot_with(&pids, None);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("no LLVM tools in"), "{err}");
        std::fs::rename(&away, &tools).unwrap();
        let profdata = tools.join("llvm-profdata");
        script(&profdata, "kill -9 $$\n");
        let (code, out, err) = llvm_snapshot_with(&pids, None);
        assert_eq!(code, Some(3), "{out}{err}");
        assert!(err.contains("llvm-profdata did not run (137)"), "{err}");
        script(&profdata, FAKE_PROFDATA);
        let files = newest_llvm(&pids, None);
        assert_eq!(
            files[0],
            ("./last.json".to_string(), export_of(&pids, "1 "))
        );
    }

    /// Runs the LLVM install with a fake rustup (that exits with
    /// `rustup_exit`) and rustc, whose sysroot has the tools when `tools`.
    /// Gives its success, its output, the target of the link, and the log of
    /// the fakes.
    #[cfg(unix)]
    fn install_llvm(
        toolchain: Option<&str>,
        rustup_exit: u8,
        tools: bool,
    ) -> (bool, String, Option<std::path::PathBuf>, String) {
        let dir = tempfile::tempdir().unwrap();
        let (bin, state) = (dir.path().join("bin"), dir.path().join("state"));
        let sysroot = dir.path().join("sysroot");
        let tools_dir = sysroot.join("lib/rustlib/x86_64-unknown-linux-gnu/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&tools_dir).unwrap();
        if tools {
            script(&tools_dir.join("llvm-profdata"), "");
            script(&tools_dir.join("llvm-cov"), "");
        }
        let log = dir.path().join("log");
        script(
            &bin.join("rustup"),
            &format!(
                "echo \"rustup $*\" >> {log}\necho 'info: rustup says hi'\nexit {rustup_exit}\n",
                log = log.display()
            ),
        );
        script(
            &bin.join("rustc"),
            &format!(
                "echo \"rustc $* [$RUSTUP_TOOLCHAIN]\" >> {log}\n\
                 case \"$1\" in --print) echo {sysroot};; -vV) printf 'rustc 1.0.0\\nhost: x86_64-unknown-linux-gnu\\n';; esac\n",
                log = log.display(),
                sysroot = sysroot.display()
            ),
        );
        let command = install_command(Tool::Llvm, &state.display().to_string(), toolchain).unwrap();
        let (code, out, err) = run_sh_with(&command, Some(&bin));
        let link = std::fs::read_link(state.join(LLVM_TOOLS)).ok();
        let log = std::fs::read_to_string(&log).unwrap_or_default();
        (
            code == Some(0),
            out + &err,
            link.filter(|l| *l == tools_dir),
            log,
        )
    }

    #[cfg(unix)]
    #[test]
    fn llvm_install_adds_the_tools_and_links_them() {
        let (ok, out, link, log) = install_llvm(None, 0, true);
        assert!(ok && link.is_some(), "{out}");
        assert_eq!(
            log,
            "rustup component add llvm-tools\nrustc --print sysroot []\nrustc -vV []\n"
        );
        let (ok, out, link, log) = install_llvm(Some("stable"), 0, true);
        assert!(ok && link.is_some(), "{out}");
        assert_eq!(
            log,
            "rustup toolchain install stable --profile minimal --component llvm-tools\n\
             rustc --print sysroot [stable]\nrustc -vV [stable]\n"
        );
        // rustup fails: the install fails, with no link.
        let (ok, out, link, log) = install_llvm(None, 1, true);
        assert!(!ok && link.is_none(), "{out}");
        assert!(out.contains("rustup says hi"), "{out}");
        assert_eq!(log, "rustup component add llvm-tools\n");
        // No tools in the sysroot.
        let (ok, out, link, _) = install_llvm(None, 0, false);
        assert!(!ok && link.is_none(), "{out}");
        assert!(out.contains("iii-fx-coverage: no LLVM tools in"), "{out}");
    }
    /// A stub that is missing or does not start fails the install: sh finds no
    /// other rustup, rustc, pip or python.
    #[cfg(unix)]
    #[test]
    fn an_install_with_a_broken_stub_fails() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (bin, state) = (dir.path().join("bin"), dir.path().join("state"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        let state = state.display().to_string();
        for (tool, stub, good) in [
            (Tool::Llvm, "rustup", None),
            (Tool::Llvm, "rustc", Some("rustup")),
            (Tool::CoveragePy, "pip", None),
            (Tool::CoveragePy, "python", Some("pip")),
        ] {
            if let Some(good) = good {
                script(&bin.join(good), "exit 0\n");
            }
            let command = install_command(tool, &state, Some("stable")).unwrap();
            let fails = |why: &str, says: &str| {
                let (code, out, err) = run_sh_with(&command, Some(&bin));
                assert!(code.is_some_and(|c| c != 0), "{stub} {why}: {out}{err}");
                let text = out + &err;
                // Bash and dash have other words between the two.
                let told = |line: &str| line.contains(&format!("{stub}: ")) && line.contains(says);
                assert!(text.lines().any(told), "{why}: {text}");
            };
            let path = bin.join(stub);
            fails("is missing", "not found");
            script(&path, "echo ran\n");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            fails("has no x mode", "Permission denied");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            // Linux does not start a program that is open for write.
            #[cfg(target_os = "linux")]
            {
                let open = std::fs::OpenOptions::new().append(true).open(&path);
                fails("is busy", "Text file busy");
                drop(open.unwrap());
            }
            std::fs::remove_file(&path).unwrap();
        }
    }
}
