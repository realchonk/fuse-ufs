#!/usr/bin/env python3
"""Regression tests for experiment mountpoint selection (no sudo or devices)."""
import importlib.util
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

TOOL = Path(__file__).with_name('ps5-experiments.py')
spec = importlib.util.spec_from_file_location('ps5_experiments', TOOL)
e = importlib.util.module_from_spec(spec)
spec.loader.exec_module(e)


class MountpointTests(unittest.TestCase):
    def test_sg_and_sf_restore_labels(self):
        self.assertIsNotNone(e.LABEL.fullmatch('SG20'))
        self.assertEqual(e.references('SH1'),[('--previous','SH0'),('--baseline','SH0')])
        self.assertEqual(e.references('SG2'),[('--previous','SG1'),('--baseline','SG0')])
        self.assertEqual(e.references('SF16'),[('--baseline','SF1')])

    def test_discover_all_valid_image_and_summary_labels(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            images, study = root / 'images', root / 'study'
            images.mkdir()
            study.mkdir()
            args = SimpleNamespace(image_dir=images, study_dir=study)
            for name in ('s0-ps5.img', 's9-ps5.img', 'sa0-ps5.img',
                         'sg32-ps5.img', 'ps5.img', 'sx0-ps5.img'):
                (images / name).touch()
            for name in ('S1', 'SA0', 'SB2', 'SX1'):
                (study / (name + e.SUFFIX)).touch()
            (images / 's8-ps5.img').mkdir()
            (study / ('S7' + e.SUFFIX)).mkdir()
            self.assertEqual(e.discover(args, images=True),
                             ['S0', 'S1', 'S9', 'SA0', 'SB2', 'SE-baseline', 'SG32'])
            self.assertEqual(e.discover(args, images=False), ['S1', 'SA0', 'SB2'])
            (study / ('SE-baseline' + e.SUFFIX)).touch()
            self.assertEqual(e.discover(args, images=False),
                             ['S1', 'SA0', 'SB2', 'SE-baseline'])

    def test_new_capture_requires_explicit_mountpoint(self):
        args = SimpleNamespace(device=Path('/dev/disk/by-id/test'), mountpoint=None)
        with patch.object(e, 'completed', return_value=False), patch.object(e, 'command') as cmd:
            with self.assertRaisesRegex(ValueError, '--mountpoint is required'):
                e.capture(args, ['SB0'])
            cmd.assert_not_called()

    def test_completed_capture_needs_no_mountpoint(self):
        args = SimpleNamespace(device=None, mountpoint=None)
        with patch.object(e, 'completed', return_value=True), patch.object(e, 'command') as cmd:
            e.capture(args, ['SB0'])
            cmd.assert_not_called()


if __name__ == '__main__':
    unittest.main()
