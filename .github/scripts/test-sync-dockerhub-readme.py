#!/usr/bin/env python3
"""sync-dockerhub-readme.py 的离线回归测试。"""

import importlib.util
import io
import json
import unittest
import urllib.error
from pathlib import Path

SCRIPT = Path(__file__).with_name("sync-dockerhub-readme.py")
SPEC = importlib.util.spec_from_file_location("sync_dockerhub_readme", SCRIPT)
MOD = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MOD)


class FakeResp:
    def __init__(self, status: int, body: bytes):
        self.status = status
        self._body = body

    def read(self) -> bytes:
        return self._body

    def __enter__(self):
        return self

    def __exit__(self, *args):
        return False


class TestSyncDockerHubReadme(unittest.TestCase):
    def test_rewrite_readme_links(self):
        src = (
            "![首页](docs/images/home.png)\n"
            '<img src="docs/images/poster.png" width="300">\n'
            "[许可](LICENSE) [外链](https://example.com/a)\n"
        )
        out = MOD.rewrite_readme(src, repo="Akari-Ushio/banri", ref="main")
        self.assertIn("https://raw.githubusercontent.com/Akari-Ushio/banri/main/docs/images/home.png", out)
        self.assertIn('src="https://raw.githubusercontent.com/Akari-Ushio/banri/main/docs/images/poster.png"', out)
        self.assertIn("[许可](https://github.com/Akari-Ushio/banri/blob/main/LICENSE)", out)
        self.assertIn("[外链](https://example.com/a)", out)

    def test_login_http_error_redacts_body(self):
        secret_leak = "SENSITIVE_SERVER_DIAGNOSTIC_OR_TOKEN_XYZ"

        def opener(req, timeout=30):
            raise urllib.error.HTTPError(
                req.full_url, 401, "Unauthorized", None, io.BytesIO(secret_leak.encode())
            )

        err = io.StringIO()
        code = MOD.sync(
            image="akariushio/banri",
            username="u",
            password="p",
            full_description="hi",
            opener=opener,
            err=err,
        )
        self.assertEqual(code, 1)
        self.assertEqual(err.getvalue().strip(), "Docker Hub login 失败：HTTP 401")
        self.assertNotIn(secret_leak, err.getvalue())

    def test_patch_http_error_redacts_body(self):
        secret_leak = "SECRET_JWT_ECHO_12345"

        def opener(req, timeout=30):
            if req.full_url.endswith("/users/login/"):
                return FakeResp(200, json.dumps({"token": "fake-jwt"}).encode())
            raise urllib.error.HTTPError(
                req.full_url, 403, "Forbidden", None, io.BytesIO(secret_leak.encode())
            )

        err = io.StringIO()
        code = MOD.sync(
            image="akariushio/banri",
            username="u",
            password="p",
            full_description="hi",
            opener=opener,
            err=err,
        )
        self.assertEqual(code, 1)
        self.assertEqual(err.getvalue().strip(), "Docker Hub patch_readme 失败：HTTP 403")
        self.assertNotIn(secret_leak, err.getvalue())
        self.assertNotIn("fake-jwt", err.getvalue())

    def test_invalid_json_returns_fixed_error(self):
        def opener(req, timeout=30):
            return FakeResp(200, b"not-json-SECRET_BODY")

        err = io.StringIO()
        code = MOD.sync(
            image="akariushio/banri",
            username="u",
            password="p",
            full_description="hi",
            opener=opener,
            err=err,
        )
        self.assertEqual(code, 1)
        self.assertEqual(err.getvalue().strip(), "Docker Hub login 失败：响应格式无效")
        self.assertNotIn("SECRET_BODY", err.getvalue())


if __name__ == "__main__":
    unittest.main()
