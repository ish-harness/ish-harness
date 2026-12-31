"""Tests of the parts of scripts/smoke_tls_model_call.py that run on any platform: the certificates, the HTTPS stub and the
failure classification (run: python3 -m pytest scripts/test_smoke_tls_model_call.py)."""

import json
import os
import shutil
import ssl
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import smoke_tls_model_call as smoke  # noqa: E402


@unittest.skipIf(shutil.which("openssl") is None, "needs the openssl command")
class HttpsStubTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.ca, certificate, key = smoke.make_certificates(Path(self.tmp.name))
        self.certificate = certificate
        self.server = smoke.start_https_server(certificate, key)
        self.port = self.server.server_address[1]

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.tmp.cleanup()

    def test_the_server_is_trusted_with_the_ca_and_refused_without(self):
        smoke.check_server(self.port, self.ca, 10)

    def test_a_chat_completion_over_https_for_localhost_and_127_0_0_1(self):
        context = ssl.create_default_context(cafile=str(self.ca))
        before = smoke.Counting.posts
        for host in ("localhost", "127.0.0.1"):
            request = urllib.request.Request(
                f"https://{host}:{self.port}/v1/chat/completions", data=json.dumps({"model": "stub-model", "messages": []}).encode(),
                headers={"content-type": "application/json"})
            with urllib.request.urlopen(request, context=context, timeout=10) as response:
                body = json.load(response)
            self.assertEqual(body["choices"][0]["message"]["content"], smoke.stub_model_server.STUB_TEXT)
        self.assertEqual(smoke.Counting.posts, before + 2)

    def test_a_client_without_the_ca_never_reaches_the_handler(self):
        before = smoke.Counting.posts
        with self.assertRaises(urllib.error.URLError) as caught:
            urllib.request.urlopen(f"https://localhost:{self.port}/v1/models", context=ssl.create_default_context(), timeout=10)
        self.assertIsInstance(caught.exception.reason, ssl.SSLCertVerificationError)
        self.assertEqual(smoke.Counting.posts, before)

    def test_the_ca_is_a_ca_and_the_leaf_is_not(self):
        context = ssl.create_default_context(cafile=str(self.ca))
        ca = context.get_ca_certs()
        self.assertEqual(len(ca), 1)
        self.assertEqual(dict(x[0] for x in ca[0]["subject"])["commonName"], "ish TLS smoke throwaway CA")
        leaf = subprocess.run(["openssl", "x509", "-in", str(self.certificate), "-noout", "-text"],
                              capture_output=True, text=True, check=True).stdout
        self.assertIn("CA:FALSE", leaf)
        self.assertNotIn("CA:TRUE", leaf)


class FailureTextTest(unittest.TestCase):
    def test_tls_failures_are_recognised(self):
        for text in ("invalid peer certificate: UnknownIssuer", "certificate verify failed", "TLS handshake eof",
                     "error trying to connect: tls: unknown authority"):
            self.assertTrue(smoke.TLS_FAILURE.search(text), text)

    def test_a_bare_transport_error_is_not_taken_for_a_tls_failure(self):
        for text in ("error sending request for url (https://localhost:1/v1/chat/completions)", "connection refused",
                     "HTTP request error: for https://localhost:443/v1: timed out"):
            self.assertFalse(smoke.TLS_FAILURE.search(text), text)

    def test_the_sdk_part_refuses_a_non_linux_host(self):
        if sys.platform.startswith("linux"):
            self.skipTest("Linux runs the SDK part")
        self.assertEqual(smoke.main([]), 1)

    def test_child_environment(self):
        os.environ["SSL_CERT_DIR"] = "/somewhere"
        try:
            env = smoke.child_env(None, None)
            self.assertNotIn("SSL_CERT_DIR", env)
            self.assertNotIn("SSL_CERT_FILE", env)
            self.assertNotIn("ISH_NATIVE_LIBRARY", env)
            env = smoke.child_env(Path("/lib.so"), Path("/ca.pem"))
            self.assertEqual((env["SSL_CERT_FILE"], env["ISH_NATIVE_LIBRARY"]), ("/ca.pem", "/lib.so"))
        finally:
            del os.environ["SSL_CERT_DIR"]


if __name__ == "__main__":
    unittest.main()
