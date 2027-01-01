//! Execute a linked Wasm module using its target's entry and import convention.
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Output},
};
use trout_check::TargetProfile;

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(format!("{name}{}", env::consts::EXE_SUFFIX)))
        .find(|path| {
            let Ok(meta) = fs::metadata(path) else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                meta.is_file() && meta.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            meta.is_file()
        })
}

enum Kind {
    Node,
    Wasmtime,
    Wasmer,
    Custom,
}

pub struct Runner {
    kind: Kind,
    path: PathBuf,
    wasi: bool,
}

impl Runner {
    pub fn discover(target: TargetProfile) -> Result<Self, String> {
        let wasi = target.is_wasi();
        let names: &[&str] = if wasi {
            &["wasmtime", "wasmer", "node"]
        } else {
            &["node"]
        };
        let path = env::var_os("TROUT_WASM_RUNNER")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| names.iter().find_map(|name| find_on_path(name)))
            .ok_or_else(|| {
                format!(
                    "running {} requires {}; install one on PATH or set TROUT_WASM_RUNNER",
                    target.triple,
                    names.join(" or ")
                )
            })?;
        let kind = if !wasi {
            Kind::Node
        } else {
            match path.file_stem().and_then(|p| p.to_str()) {
                Some("node" | "nodejs") => Kind::Node,
                Some("wasmtime") => Kind::Wasmtime,
                Some("wasmer") => Kind::Wasmer,
                _ => Kind::Custom,
            }
        };
        Ok(Self { kind, path, wasi })
    }

    /// WASI commands receive argv; freestanding modules expose the named function.
    pub fn execute(&self, module: &Path, export: &str, args: &[String]) -> io::Result<Output> {
        self.command(module, export, args)
            .output()
            .map_err(|e| self.failed(e))
    }

    /// Like [`Self::execute`], with this process's own standard streams.
    pub fn execute_inherited(
        &self,
        module: &Path,
        export: &str,
        args: &[String],
    ) -> io::Result<ExitStatus> {
        self.command(module, export, args)
            .status()
            .map_err(|e| self.failed(e))
    }

    fn failed(&self, e: io::Error) -> io::Error {
        io::Error::new(
            e.kind(),
            format!(
                "failed to execute Wasm runner '{}': {e}",
                self.path.display()
            ),
        )
    }

    fn command(&self, module: &Path, export: &str, args: &[String]) -> Command {
        let mut cmd = Command::new(&self.path);
        match self.kind {
            Kind::Node => {
                let js = if self.wasi {
                    NODE_WASI
                } else {
                    NODE_FREESTANDING
                };
                cmd.args(["--no-warnings", "-e", js, "--"]).arg(module);
                if !self.wasi {
                    cmd.arg(export);
                }
            }
            Kind::Wasmtime => {
                cmd.args(["run", "--dir=."]).arg(module);
            }
            Kind::Wasmer => {
                cmd.args(["run", "--dir=."]).arg(module).arg("--");
            }
            Kind::Custom => {
                cmd.arg(module);
            }
        }
        cmd.args(args);
        cmd
    }
}

const NODE_WASI: &str = r#"
const { WASI } = require('node:wasi');
const fs = require('node:fs');
const [file, ...args] = process.argv.slice(1);
const wasi = new WASI({ version: 'preview1', args: [file, ...args], preopens: { '.': '.' }, returnOnExit: true });
WebAssembly.instantiate(fs.readFileSync(file), { wasi_snapshot_preview1: wasi.wasiImport })
  .then(({ instance }) => { process.exitCode = wasi.start(instance); })
  .catch(err => { console.error(String(err)); process.exitCode = 1; });
"#;

const NODE_FREESTANDING: &str = r#"
const fs = require('node:fs');
const [file, exportName] = process.argv.slice(1);
let instance;
const line = value => { process.stdout.write(value); process.stdout.write('\n'); };

// Round the exact binary64 value to six significant decimal digits (printf
// %g uses ties-to-even, whereas JS toPrecision rounds a tie upwards).
function floatText(value) {
  const view = new DataView(new ArrayBuffer(8));
  view.setFloat64(0, value);
  const bits = view.getBigUint64(0);
  const sign = bits >> 63n ? '-' : '';
  if (Number.isNaN(value)) return sign + 'nan';
  if (!Number.isFinite(value)) return sign + 'inf';
  if (value === 0) return sign + '0';
  const biased = Number((bits >> 52n) & 2047n);
  const significand = (bits & ((1n << 52n) - 1n)) + (biased ? 1n << 52n : 0n);
  const binaryExp = Math.max(biased, 1) - 1075;
  let exp = Number(value.toExponential().split('e')[1]);
  const scale = 5 - exp;
  const num = (significand << BigInt(Math.max(0, binaryExp))) * 10n ** BigInt(Math.max(0, scale));
  const den = (1n << BigInt(Math.max(0, -binaryExp))) * 10n ** BigInt(Math.max(0, -scale));
  let q = num / den;
  const twiceRemainder = 2n * (num % den);
  if (twiceRemainder > den || (twiceRemainder === den && q % 2n === 1n)) q++;
  if (q === 1000000n) { q /= 10n; exp++; }
  const digits = q.toString();
  const fraction = s => { const f = s.replace(/0+$/, ''); return f ? '.' + f : ''; };
  if (exp < -4 || exp >= 6)
    return sign + digits[0] + fraction(digits.slice(1)) + 'e' + (exp < 0 ? '-' : '+') + String(Math.abs(exp)).padStart(2, '0');
  if (exp < 0) return sign + '0.' + '0'.repeat(-exp - 1) + digits.replace(/0+$/, '');
  return sign + digits.slice(0, exp + 1) + fraction(digits.slice(exp + 1));
}

const trout = {
  print_i64: n => line(n.toString()),
  print_f64: n => line(floatText(n)),
  print_str(ptr) {
    const memory = new Uint8Array(instance.exports.memory.buffer);
    const start = ptr >>> 0;
    const end = memory.indexOf(0, start);
    if (end < 0) throw new RangeError('unterminated Trout string');
    line(Buffer.from(memory.subarray(start, end)));
  },
  print_bytes(ptr, len) {
    const bytes = new Uint8Array(instance.exports.memory.buffer, ptr >>> 0, Number(len));
    line(Buffer.from(bytes));
  }
};
WebAssembly.instantiate(fs.readFileSync(file), { trout }).then(result => {
  instance = result.instance;
  const code = instance.exports[exportName]();
  process.exitCode = Number(BigInt(code ?? 0) & 255n);
}).catch(err => { console.error(String(err)); process.exitCode = 1; });
"#;
