"""Negative controls for release gate inputs. Run with python ci/test_windows_parity.py."""
from contextlib import redirect_stdout
from hashlib import sha256
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from test_portable_packages import EXPECTED
import windows_parity as gate


class GateTests(unittest.TestCase):
    def test_wrong_lock_bytes(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(io.StringIO()):
            root = Path(tmp)
            for host in ('ubuntu-latest', 'macos-15', 'windows-latest'):
                folder = root / f'portable-packages-{host}'
                folder.mkdir()
                for mode in ('LF', 'CRLF'):
                    path = folder / f'{mode}.json'
                    path.write_text(json.dumps(dict(mode=mode, hashes=EXPECTED)))
            with patch.object(gate, 'OUT', root):
                gate.locks(root)
                changed = {**EXPECTED, 'trout.lock': sha256(b'changed by one host').hexdigest()}
                path.write_text(json.dumps(dict(mode=mode, hashes=changed)))
                with self.assertRaisesRegex(ValueError, 'windows-latest'):
                    gate.locks(root)

    def test_wrong_backend(self):
        results = dict.fromkeys(['mir', *gate.MODES], (0, 'ok', ''))
        gate.compare(results)
        results['thin'] = (1, 'ok', '')
        with self.assertRaises(ValueError):
            gate.compare(results)

    def test_missing_suite(self):
        passing = set().union(*gate.REQUIRED.values())
        gate.audit(passing)
        with self.assertRaisesRegex(ValueError, 'services'):
            gate.audit(passing.difference(gate.REQUIRED['services']))

    def test_missing_proof_evidence(self):
        row = dict(has_obligations=True, status='proven', tier='tier0_builtin',
                   obligations=[dict(status='proven')], cert_hash='sha256:' + 'a' * 64)
        report = dict(verified=True, total_obligations=1, disk_proof_hits=0, reports=[row])
        gate.certified(report)
        del row['cert_hash']
        with self.assertRaises(ValueError):
            gate.certified(report)
        report.update(total_obligations=0, reports=[])
        with self.assertRaises(ValueError):
            gate.certified(report)


if __name__ == '__main__':
    unittest.main()
