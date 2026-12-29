"""Audit real MSVC test discovery and verify portable results without a shell."""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'target/windows-diagnostics'
SUFFIX = '.exe' if os.name == 'nt' else ''
DEBUG = Path(os.getenv('CARGO_TARGET_DIR', ROOT / 'target')) / 'debug'
CLI = Path(os.getenv('TROUT_BIN', DEBUG / ('trout' + SUFFIX)))
MODES = {'cranelift': ['--backend', 'cranelift'], 'llvm': ['--release'],
         'thin': ['--release', '--lto=thin']}
TARGET = 'x86_64-pc-windows-msvc'
# Require actual passing tests, not just a successful Cargo exit or suite discovery.
REQUIRED = {
    'kernel': ['alethe_kernel_rejects_hole_and_trust_steps', 'alethe_kernel_rejects_unsound_farkas_weights'],
    'proofs': ['windows_policy_partitions_checked_certificates_and_rejects_invalid_ones',
               'windows_strict_proofs_keep_all_three_verdicts', 'emit_proofs_is_an_unknown_option',
               'dependency_proofs_folder_is_ignored', 'multi_package_counts_use_the_new_line'],
    'linker': ['three_way_differential_moving_avg_binary64_is_bit_exact',
               'thinlto_bitcode_and_standalone_binary_match_cranelift_and_interp',
               'standalone_println_binary_dead_strips_unused_runtime_and_preserves_sim_when_referenced'],
    'registry': ['keygen_file_is_private', 'changes_file_paths_stay_inside_its_directory'],
    'native': ['large_native_stack_pool_matches_interpreter_including_thin_lto',
               'virtual_memory_and_disjoint_shared_chunks_match_on_all_backends',
               'win64_interpreter_reference_and_unsupported_imports'],
    'services': ['tls_listener_survives_malformed_client_rejects_wrong_name_and_serves_http',
                 'a_connect_deadline_never_returns_a_pending_socket_as_connected',
                 'native_rendezvous_and_deterministic_replay',
                 'three_way_differential_bounded_reuse_fifo_and_capacities',
                 'cancellation_fault_injection_fail_fast_reuse_early_return_and_outer_race'],
    'packages': ['workspace_mvs_cli_commands_update_and_offline_vendor_build'],
    'editors': ['trout_lsp_binary_end_to_end_v02_intelligence', 'trout_mcp_binary_end_to_end_all_12_tools'],
}


def require(ok, detail):
    if not ok:
        raise ValueError(detail)


def save(name, value):
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / name).write_text(json.dumps(value, indent=2) + '\n', encoding='utf-8')


def audit(names):
    for group, tests in REQUIRED.items():
        missing = sorted(set(tests) - names)
        require(not missing, f'{group} missing passing tests: {missing}')


def workspace():
    counts = Counter()
    names = set()
    suite = 'unknown'
    cmd = ['cargo', 'test', '--workspace', '--locked', '--no-fail-fast', '--', '--format', 'pretty']
    with (OUT / 'workspace.log').open('w', encoding='utf-8') as log, subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, encoding='utf-8', errors='replace') as proc:
        for line in proc.stdout:
            print(line, end='', flush=True)
            log.write(line)
            if match := re.match(r'\s*(?:Running|Doc-tests) (.+)', line):
                # Keep the executable name so different crates' src/lib.rs
                # counts and identically named integration suites stay distinct.
                suite = match[1].strip()
            if match := re.fullmatch(r'test (.+) \.\.\. ok', line.strip()):
                names.add(match[1].split('::')[-1])
                counts[suite] += 1
        code = proc.wait()
    save('suites.json', dict(passed=sum(counts.values()), suites=counts,
                             required=REQUIRED, exit_code=code))
    require(code == 0, f'cargo test failed with {code}, see workspace.log')
    audit(names)


def run(args, status=0):
    result = subprocess.run(args, capture_output=True, timeout=1200)
    require(result.returncode == status,
            f'{args}: expected {status}, got {result.returncode}: {result.stderr[-1500:]!r} {result.stdout[-800:]!r}')
    return result.stdout


def invoke(*args, status=0):
    return json.loads(run([CLI, *args, '--json'], status))


def certified(report):
    require(report['verified'] and report['total_obligations'] > 0 and not report['disk_proof_hits'], report)
    rows = [r for r in report['reports'] if r['has_obligations']]
    require(sum(len(r['obligations']) for r in rows) == report['total_obligations'], rows)
    for row in rows:
        require(row['status'] == 'proven' and row.get('tier') == 'tier0_builtin'
                and re.fullmatch('sha256:[0-9a-f]{64}', row.get('cert_hash', ''))
                and all(o['status'] == 'proven' for o in row['obligations']), row)


def proofs():
    cases = {
        'proven': 'fn identity(x: i64) -> i64 ens ret == x { x }',
        'refuted': 'fn bad(x: i64) -> i64 ens ret == x { 0 }',
        'unknown': 'fn sq(x: i64) -> i64 ens ret == x * x { x * x }',
    }
    with tempfile.TemporaryDirectory() as temp:
        for expected, source in cases.items():
            path = Path(temp) / (expected + '.tr')
            path.write_text(source, encoding='utf-8')
            report = invoke('verify', '--strict', '--target', TARGET, '--cache-dir', temp, path,
                            status=0 if expected == 'proven' else 1)
            save(expected + '.json', report)
            row, = report['reports']
            require(row['status'] == expected and row['obligation_count'] > 0, row)
            if expected == 'proven':
                certified(report)
            else:
                require(not report['verified'] and not row.get('cert_hash'), row)
                if expected == 'unknown':
                    require(any(o['kind'] == 'unsupported_theory_tier0' for o in row['obligations']), row)


def compare(observed):
    require(set(observed) == {'mir', *MODES} and len(set(observed.values())) == 1, observed)


def differential():
    reference = DEBUG / 'examples' / ('parity_reference' + SUFFIX)
    results = {}
    for path in ['ci/win64/shared.tr', 'crates/trout-cli/tests/fixtures/large_pool.tr',
                 'crates/trout-cli/tests/fixtures/virtual_shared.tr']:
        ref = subprocess.run([reference, path], capture_output=True, timeout=60)
        require(ref.returncode == (37 if path.endswith('/shared.tr') else 0) and ref.stdout, ref)
        values = {'mir': (ref.returncode, ref.stdout.decode(), ref.stderr.decode())}
        for mode, flags in MODES.items():
            r = invoke('run', *flags, path, status=ref.returncode)
            require(r['backend'] == ('cranelift' if mode == 'cranelift' else 'llvm'), r)
            values[mode] = (r['exit_code'], r['stdout'], r['stderr'])
        results[path] = values
        save('differential.json', results)
        compare(values)


def replay(seed):
    save('seed.json', dict(seed=seed, replay=f'python ci/windows_parity.py replay --seed {seed}'))
    cmd = [CLI, 'sim', '--seed', str(seed), '--json']
    a = run(cmd)
    result = json.loads(a)
    trace = result['trace']
    save('trace.json', result)
    b = run(cmd)
    save('repeat.json', json.loads(b))
    require(a == b and result['deterministic'] and trace['seed'] == seed and trace['events']
            and trace['leaked_handles'] == 0 and trace['reclaim_after_ack']
            and trace['cancelled_requested'] == trace['cancelled_acked'], trace)


def standard_library():
    files = sorted(ROOT.glob('std/*.tr'))
    expected = sum(len(re.findall(r'^@(?:sim_)?test\b', p.read_text(encoding='utf-8'), re.M)) for p in files)
    require(expected > 0, 'empty std suite')
    run([CLI, 'fmt', '--check', *files])
    with tempfile.TemporaryDirectory() as cache:
        report = invoke('verify', '--strict', '--cache-dir', cache, *files)
    save('std-proof.json', report)
    certified(report)
    counts = {}
    for mode, flags in MODES.items():
        r = invoke('test', *flags, '--seed', '77', *files)
        save(f'std-{mode}.json', r)
        require(r['ok'] and r['passed'] == expected == len(r['tests']) and not r['failed'], mode)
        counts[mode] = r['passed']
    print('std tests', counts, 'obligations', report['total_obligations'])


def locks(root):
    from test_portable_packages import EXPECTED
    rows = {}
    for host in ('ubuntu-latest', 'macos-15', 'windows-latest'):
        for mode in ('LF', 'CRLF'):
            report = json.loads((root / f'portable-packages-{host}/{mode}.json').read_bytes())
            require(report['mode'] == mode and report['hashes'] == EXPECTED, (host, mode, report['hashes']))
            rows[f'{host}-{mode}'] = report['hashes']
    print(json.dumps(rows, indent=2))
    save('locks.json', rows)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('suite', choices=['workspace', 'language', 'replay', 'locks'])
    parser.add_argument('--seed', type=int, default=0xA1B2C3D4)
    args = parser.parse_args()
    os.chdir(ROOT)
    OUT.mkdir(parents=True, exist_ok=True)
    if args.suite == 'locks':
        locks(ROOT / 'target/lock-reports')
    else:
        save('host.json', dict(os=platform.platform(), python=sys.version, rust=run(['rustc', '-vV']).decode(),
                              clang=run(['clang', '--version']).decode(), sdk=os.getenv('WindowsSDKVersion'),
                              msvc=os.getenv('VCToolsVersion'), revision=os.getenv('GITHUB_SHA'),
                              fuzz_seed=os.getenv('TROUT_FUZZ_SEED')))
        if args.suite == 'workspace':
            workspace()
        else:
            replay(args.seed)
            if args.suite == 'language':
                proofs()
                differential()
                standard_library()
