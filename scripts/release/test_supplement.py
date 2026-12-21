"""Exercise the operator CLI against an isolated draft without any network."""
import hashlib
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import release


class SupplementTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.ci = root / 'ci'
        self.ci.mkdir()
        for name in ('gravity_node', 'gravity_cli', 'binary-provenance.jsonl',
                     'manifest-provenance.jsonl', 'image-provenance.jsonl'):
            (self.ci / name).write_bytes(name.encode())
        release.make_manifest(self.ci, 'v1.10.4', 'a' * 40, 'sha256:' + 'b' * 64, 27, 2)
        self.genesis = root / 'approved-genesis'
        self.genesis.write_bytes(b'{ "config" : {} }\r\n')
        self.relayer = root / 'approved-relayer'
        self.relayer.write_bytes(b'{"uri_mappings": {}}')
        self.output = root / 'additions'
        self.args = ['--directory', str(self.ci), '--tag', 'v1.10.4', '--commit', 'a' * 40,
                     '--genesis-sha256', self.digest(self.genesis),
                     '--relayer-sha256', self.digest(self.relayer)]

    @staticmethod
    def digest(path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    def cli(self, command, *args, success=True):
        result = subprocess.run([sys.executable, '-B', release.__file__, command, *self.args, *args],
                                text=True, capture_output=True)
        self.assertEqual(result.returncode == 0, success, result.stderr)
        return result.stdout

    def prepare(self, success=True):
        return self.cli('prepare', '--genesis', str(self.genesis), '--relayer', str(self.relayer),
                        '--output', str(self.output), success=success)

    def test_exact_bytes_and_full_roundtrip_including_bundles(self):
        self.prepare()
        self.assertEqual({p.name for p in self.output.iterdir()},
                         {'genesis.json', 'relayer_config.json', 'SHA256SUMS'})
        self.assertEqual((self.output / 'genesis.json').read_bytes(), self.genesis.read_bytes())
        self.assertEqual((self.output / 'relayer_config.json').read_bytes(), self.relayer.read_bytes())
        sums = self.output / 'SHA256SUMS'
        expected = {f'{self.digest(p)}  {p.name}' for directory in (self.output, self.ci)
                    for p in directory.iterdir() if p != sums}
        self.assertEqual(set(sums.read_text().splitlines()), expected)
        self.assertEqual(len(expected), 10)
        shutil.copytree(self.output, self.ci, dirs_exist_ok=True)
        pin = self.digest(sums)
        self.cli('verify-final', '--sums-sha256', pin)
        for name in ('SHA256SUMS', 'genesis.json', 'gravity_cli', 'image-provenance.jsonl'):
            path = self.ci / name
            original = path.read_bytes()
            path.write_bytes(original + b' ')
            self.cli('verify-final', '--sums-sha256', pin, success=False)
            path.write_bytes(original)
        self.cli('verify-final', '--sums-sha256', 'c' * 64, success=False)
        (self.ci / 'extra').write_text('extra')
        self.cli('verify-final', '--sums-sha256', pin, success=False)

    def test_rejects_unapproved_even_if_json_equivalent(self):
        self.genesis.write_bytes(b'{"config":{}}')
        self.prepare(success=False)
        self.assertFalse(self.output.exists())

    def test_rejects_malformed_json_even_with_matching_pin(self):
        self.relayer.write_bytes(b'{"uri_mappings":')
        self.args[-1] = self.digest(self.relayer)
        self.prepare(success=False)
        self.assertFalse(self.output.exists())

    def test_no_overwrite_or_symlink_inputs(self):
        self.output.mkdir()
        marker = self.output / 'genesis.json'
        marker.write_bytes(b'keep')
        self.prepare(success=False)
        self.assertEqual(marker.read_bytes(), b'keep')
        marker.unlink()
        self.output.rmdir()
        saved = self.genesis.rename(self.genesis.with_suffix('.original'))
        self.genesis.symlink_to(saved)
        self.prepare(success=False)
        self.assertFalse(self.output.exists())

    def test_rejects_extra_or_tampered_ci_assets_before_writing(self):
        extra = self.ci / 'SHA256SUMS'
        extra.write_text('stale')
        self.prepare(success=False)
        extra.unlink()
        (self.ci / 'gravity_cli').write_bytes(b'substitute')
        self.prepare(success=False)
        self.assertFalse(self.output.exists())


if __name__ == '__main__':
    unittest.main()
