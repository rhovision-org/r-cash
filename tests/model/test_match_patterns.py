"""Regression checks for type tests at the branded amount boundary."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import check_match as checker


class TypePatternTest(unittest.TestCase):
    def test_simple_type_needs_a_fallback(self):
        for name in ("Bool", "Int", "BigInt", "String", "Uri", "ByteArray"):
            with self.subTest(name=name):
                check, = checker.scan_matches(
                    f"match value {{ {name} => {{ ret!(value) }} _ => {{ ret!(1 / 0) }} }}"
                )
                typed, fallback = check.arms
                self.assertFalse(checker.arm_is_total(typed, check.scrutinee))
                self.assertTrue(checker.arm_is_total(fallback, check.scrutinee))

    def test_tuple_with_int_is_refutable(self):
        check, = checker.scan_matches("match (brand, value) { (b, Int) => { Nil } }")
        self.assertFalse(checker.arm_is_total(check.arms[0], check.scrutinee))
        self.assertIn(checker.pattern_kind("@(brand, Int)"), checker.LITERAL_KINDS)

    def test_similar_identifiers_still_bind(self):
        for name in ("int", "IntValue", "brand"):
            self.assertEqual(checker.pattern_kind(name), "variable")
