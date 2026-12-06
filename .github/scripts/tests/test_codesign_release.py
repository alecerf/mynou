"""codesign-release.sh against stand-ins for codesign and security.

PATH holds only the stand-ins and a few plain tools, so the script under test
can never reach a real keychain. The codesign stand-in keeps each file's
designated requirement next to it, as an ad-hoc signature's code hash until
the file is signed with an identity."""
import base64
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / ".github/scripts/codesign-release.sh"
PINNED = "7EE5D5B53E3AEFC1E65D52B3380220F353FEB06F"
FIXTURE = "0123456789ABCDEF0123456789ABCDEF01234567"
PASSWORD = "original-fixture-password-9f2c"
ARCHIVE = b"original fixture PKCS#12 archive \x00\x01\x02"
ENCODED = base64.b64encode(ARCHIVE).decode()
AD_HOC = 'cdhash H"' + "ab" * 20 + '"'

CODESIGN = r'''
import json, os, sys
args = sys.argv[1:]
with open(os.environ["STUB_LOG"], "a") as log:
    log.write(json.dumps(["codesign", *args]) + "\n")
target = args[-1]
state = target + ".requirement"
signed = os.path.exists(state)
current = open(state).read() if signed else os.environ["STUB_AD_HOC"]
if "--sign" in args:
    identity = args[args.index("--sign") + 1].lower()
    identifier = args[args.index("--identifier") + 1]
    with open(state, "w") as stream:
        stream.write(f'identifier "{identifier}" and certificate leaf = H"{identity}"')
elif "--display" in args and "--requirements" in args:
    print("Executable=" + target, file=sys.stderr)
    # The requirement an ad-hoc signature implies is shown as a comment.
    print(("designated => " if signed else "# designated => ") + current)
elif "--display" in args:
    print("Identifier=fixture", file=sys.stderr)
elif "--verify" in args:
    wanted = [arg[3:] for arg in args if arg.startswith("-R=")]
    sys.exit(3 if wanted and wanted[0] != current else 0)
'''

SECURITY = r'''
import json, os, shutil, sys
args = sys.argv[1:]
with open(os.environ["STUB_LOG"], "a") as log:
    log.write(json.dumps(["security", *args]) + "\n")
command = args[0]
if command == "list-keychains" and "-s" not in args:
    print('    "/fixture/Library/Keychains/login.keychain-db"')
elif command == "create-keychain":
    open(args[-1], "w").close()
elif command == "delete-keychain":
    os.remove(args[-1])
elif command == "import":
    if args[args.index("-P") + 1] != os.environ["STUB_PASSWORD"]:
        print("security: SecKeychainItemImport: MAC verification failed during PKCS12 import (wrong password?)", file=sys.stderr)
        sys.exit(1)
    shutil.copy(args[1], os.environ["STUB_IMPORTED"])
elif command == "find-identity":
    print("Policy: Code Signing\n  Matching identities")
    print(f'  1) {os.environ["STUB_IDENTITY"]} "Fixture signing" (CSSMERR_TP_NOT_TRUSTED)')
    print("     1 identities found")
'''


class CodesignRelease(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.root)
        stubs, tools = self.root / "stubs", self.root / "tools"
        stubs.mkdir()
        tools.mkdir()
        for name, body in (("codesign", CODESIGN), ("security", SECURITY)):
            (stubs / name).write_text(f"#!{sys.executable}\n{body}")
            (stubs / name).chmod(0o755)
        for name in ("mktemp", "rm", "sed", "tr", "base64", "openssl"):
            (tools / name).symlink_to(shutil.which(name))
        self.bash = shutil.which("bash")
        self.binary = self.root / "mynou"
        self.binary.write_bytes(b"\xcf\xfa\xed\xfe fixture executable")
        self.log = self.root / "calls.jsonl"
        self.runner = self.root / "runner"
        self.runner.mkdir()
        self.env = {"PATH": f"{stubs}:{tools}", "RUNNER_TEMP": str(self.runner),
                    "STUB_LOG": str(self.log), "STUB_AD_HOC": AD_HOC, "STUB_PASSWORD": PASSWORD,
                    "STUB_IDENTITY": FIXTURE, "STUB_IMPORTED": str(self.root / "imported.p12")}

    def run_script(self, *args, **env):
        environment = {key: value for key, value in {**self.env, **env}.items() if value is not None}
        return subprocess.run([self.bash, str(SCRIPT), str(self.binary), *args], env=environment,
                              capture_output=True, text=True, timeout=60)

    def calls(self, tool=None):
        if not self.log.exists():
            return []
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        return [call[1:] for call in calls if tool in (None, call[0])]

    def signed(self):
        return any("--sign" in call for call in self.calls("codesign"))

    def test_without_an_identity_the_ad_hoc_signature_stays(self):
        before = self.binary.read_bytes()
        for ref_type, prefix in (("branch", "No code-signing identity"), ("tag", "::warning::No code-signing identity")):
            with self.subTest(ref_type=ref_type):
                result = self.run_script(GITHUB_REF_TYPE=ref_type)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(result.stdout.startswith(prefix), result.stdout)
                self.assertIn("Designated requirement: " + AD_HOC, result.stdout)
        self.assertFalse(self.signed())
        self.assertEqual(self.calls("security"), [])
        self.assertEqual(self.binary.read_bytes(), before)

    def test_half_an_identity_is_refused_before_anything_happens(self):
        for env in ({"MYNOU_CODESIGN_P12": ENCODED}, {"MYNOU_CODESIGN_PASSWORD": PASSWORD}):
            with self.subTest(env=list(env)):
                result = self.run_script(FIXTURE, **env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("or neither", result.stderr)
        self.assertEqual(self.calls(), [])

    def test_the_identity_signs_with_the_fixed_identifier_and_the_pinned_certificate(self):
        result = self.run_script(FIXTURE.lower(), MYNOU_CODESIGN_P12=ENCODED, MYNOU_CODESIGN_PASSWORD=PASSWORD,
                                 GITHUB_ACTIONS="true")
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = f'identifier "org.mynou.mynou" and certificate leaf = H"{FIXTURE.lower()}"'
        self.assertIn("Designated requirement: " + expected, result.stdout)
        sign = next(call for call in self.calls("codesign") if "--sign" in call)
        self.assertEqual(sign[sign.index("--sign") + 1], FIXTURE)
        self.assertEqual(sign[sign.index("--identifier") + 1], "org.mynou.mynou")
        self.assertIn("--force", sign)
        self.assertIn("--timestamp=none", sign)
        self.assertIn(["--verify", "--strict", "-R=" + expected, str(self.binary)], self.calls("codesign"))
        # The archive reached the keychain intact, and the secrets never reach the log.
        self.assertEqual((self.root / "imported.p12").read_bytes(), ARCHIVE)
        for secret in (PASSWORD, ENCODED, ENCODED[:24]):
            self.assertNotIn(secret, result.stdout + result.stderr)
        # The temporary keychain is deleted, the search list restored and the folder removed.
        security = self.calls("security")
        keychain = next(call[-1] for call in security if call[0] == "create-keychain")
        self.assertIn(["delete-keychain", keychain], security)
        self.assertEqual(security[-2][:4], ["list-keychains", "-d", "user", "-s"])
        self.assertNotIn(keychain, security[-2])
        self.assertFalse(Path(keychain).exists())
        self.assertEqual(list(self.runner.iterdir()), [])

    def test_another_identity_a_wrong_password_or_bad_text_never_signs(self):
        cases = [
            # Another identity than the one asked for, or than the pinned one.
            ("does not hold the certificate " + FIXTURE, {"STUB_IDENTITY": "F" * 40}, (FIXTURE,)),
            ("does not hold the certificate " + PINNED, {}, ()),
            ("Cannot import", {"MYNOU_CODESIGN_PASSWORD": "original-wrong-password"}, (FIXTURE,)),
            # GNU base64 refuses this text; another decoder's bytes fail the import.
            ("", {"MYNOU_CODESIGN_P12": "not base64 at all!", "STUB_PASSWORD": "never matches"}, (FIXTURE,)),
        ]
        for message, env, args in cases:
            with self.subTest(message=message, env=list(env)):
                self.log.unlink(missing_ok=True)
                environment = {"MYNOU_CODESIGN_P12": ENCODED, "MYNOU_CODESIGN_PASSWORD": PASSWORD, **env}
                result = self.run_script(*args, **environment)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertFalse(self.signed())
                self.assertNotIn(PASSWORD, result.stdout + result.stderr)
                self.assertEqual(list(self.runner.iterdir()), [])

    def test_a_malformed_certificate_hash_or_a_missing_executable_is_refused(self):
        for value in ("1234", "Z" * 40):
            with self.subTest(value=value):
                result = self.run_script(value)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("40 hexadecimal digits", result.stderr)
        self.binary.unlink()
        self.binary.symlink_to(self.root / "calls.jsonl")
        result = self.run_script(FIXTURE)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("is not an ordinary file", result.stderr)
        self.assertEqual(self.calls(), [])


if __name__ == "__main__":
    unittest.main()
