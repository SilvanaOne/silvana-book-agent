"""Reports keys of any kind (public or private, real or made up) in what git would add, by path, line and kind, never by
value; --history counts them by kind and path in every blob the refs reach, and --self-test checks every rule."""

import ast
import base64
import concurrent.futures
import contextlib
import binascii
import bisect
import hashlib
import io
import os
import re
import stat
import subprocess
import sys
import tempfile
import warnings

ALLOWED = "scripts/ci/keys-allowed.toml"
MAX_SCAN = 64 << 20
USAGE = "usage: keys.py [--history] [--enforce] | --self-test"

NAMES = re.compile("|".join([
    r"(^|/)[^/]+\.(pem|key|p12|pfx|jks|keystore|ppk|p8|pk8|der|crt|cer|pub|gpg|pgp|kbx|asc|seed|sr01)$",
    r"(^|/)[^/]*[-_.]key\.json$",
    r"(^|/)id_(rsa|dsa|ecdsa|ed25519|ed448|xmss)(_sk)?(-cert)?(\.pub)?$",
    r"(^|/)(authorized_keys[^/]*|authorized_principals[^/]*|allowed_signers[^/]*|(ssh_)?known_hosts[^/]*)$",
    r"(^|/)(ssh_host_[^/]*|[^/]*-cert\.pub)$",
    r"(^|/)(\.ssh|\.gnupg|authorized_keys[^/]*)/",
]), re.IGNORECASE)
# An armor line, header lines such as DEK-Info or Comment, then a body of 40 or more base64 characters, as a file or a
# source's string literals hold it; OpenPGP ends the body with a checksum line, and its messages and signatures pass.
ARMOR = re.compile(r"-----BEGIN (?!PGP (?:SIGNED )?(?:MESSAGE|SIGNATURE)-)[A-Z0-9 ]{3,60}-----")
PEM_GAP = r"""(?:\\[nr]|\\\r?\n|["'`][ \t]*[+,]?\s*["'`]|\s)"""
PEM_GAPS = re.compile(PEM_GAP)
PEM_HEADERS = re.compile(r"(?:" + PEM_GAP + r"*[A-Za-z][A-Za-z0-9-]*: (?:(?!\\[nr])[^\r\n])*)*")
PEM_BODY = re.compile(r"(?:[A-Za-z0-9+/=]|" + PEM_GAP + r")*")
PGP_CHECKSUM = re.compile(r"=[A-Za-z0-9+/]{4}$")
MARKS = [
    (re.compile(r"---- BEGIN SSH2 [A-Z0-9 ]{3,40} ----"), "an SSH2 key block"),
    (re.compile(r"PuTTY-User-Key-File-[0-9]+: "), "a PuTTY key"),
    (re.compile(r"AGE-SECRET-KEY-1[02-9AC-HJ-NP-Z]{58}|(?<![0-9a-z])age1[02-9ac-hj-np-z]{58}(?![0-9a-z])"), "an age key"),
    (re.compile(r"b3BlbnNza[C]1rZXktdjE"), "an OpenSSH private key in base64"),
    (re.compile(r"""TEST_KEY_SEED["']?\s*[=:]\s*["']?[0-9A-Fa-f]{64}"""), "a test key seed"),
]
OPENSSH_MAGIC = b"openssh-key-v1\x00"
# A root seed's paper sheet (agent-logic root_seed.rs): numbered lines of 8 bytes, each with a check byte.
SHEET_LINE = re.compile(r"""(?m)^[ \t]*["'`]?([0-9]{2})((?:[ \t]+[0-9A-Fa-f]{4}){4})[ \t]+([0-9A-Fa-f]{2})["'`]?,?[ \t]*\r?$""")
# A JSON Web Key: a key type, and in the same object a member of key bytes in base64url (16 bytes or more).
JWK = re.compile(r"""(?<![A-Za-z0-9_])["']?kty["']?\s*:\s*["'](?:EC|RSA|OKP|oct|AKP)["']""")
JWK_VALUE = re.compile(r"""(?<![A-Za-z0-9_])["']?(?:x|y|d|n|k|p|q|dp|dq|qi|pub|priv|seed)["']?\s*:\s*["']"""
                       r"""[A-Za-z0-9_-]{22,}={0,2}["']""")
PEM_FOUND, JWK_FOUND, NAMED = "a PEM block", "a JSON Web Key", "a key file by its name"
# Key bytes in other encodings, each run decoded and checked as a file's bytes are: base64, base64url and hex in runs
# or lines, separated hex, dumps, byte lists and bytes literals; split string literals are joined first.
BYTE = r"(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])"
SIGNED = r"(?:-(?:12[0-8]|1[01][0-9]|[1-9][0-9]?)|" + BYTE + r")(?:_?[iu]8)?"
GAP = r"(?:\s|//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/|#[^\n]*)*"
HEX_BYTE = r"(?:\(byte\)\s*)?0[xX][0-9A-Fa-f]{1,2}(?:_?[iu]8)?"
HEX_GAP = r"(?::[ \t]*(?:\r?\n[ \t]*)?|[ \t]+(?:\r?\n[ \t]*)?|\r?\n[ \t]*)"
ENCODED = [
    (re.compile(r"(?<![A-Za-z0-9+/_-])[A-Za-z0-9+/]{40,}={0,2}(?![A-Za-z0-9+/_-])"), "base64"),
    (re.compile(r"(?<![A-Za-z0-9+/_-])[A-Za-z0-9+/]{16,}(?:[ \t]*\r?\n[ \t]*[A-Za-z0-9+/]+)+={0,2}"), "base64 lines"),
    (re.compile(r"(?<![A-Za-z0-9_-])(?=[A-Za-z0-9]*[_-])[A-Za-z0-9_-]{40,}={0,2}"), "base64url"),
    (re.compile(r"(?<![0-9A-Fa-f])(?:[0-9A-Fa-f]{2}){32,}(?![0-9A-Fa-f])"), "hex"),
    (re.compile(r"(?<![0-9A-Fa-f])[0-9A-Fa-f]{16,}(?:[ \t]*\r?\n[ \t]*[0-9A-Fa-f]+)+"), "hex lines"),
    (re.compile(r"(?<![0-9A-Fa-f:])(?:[0-9A-Fa-f]{2}" + HEX_GAP + r"){31,}[0-9A-Fa-f]{2}(?![0-9A-Fa-f])"), "separated hex"),
    (re.compile(r"(?m)(?:^[0-9A-Fa-f]{7,8}(?:: | {2})[0-9A-Fa-f]{2}.*(?:\r?\n|\Z)){2,}"), "dump"),
    (re.compile(r"(?:" + HEX_BYTE + GAP + r"," + GAP + r"){31,}" + HEX_BYTE), "0x"),
    (re.compile(r"(?<![\w.])(?:" + SIGNED + GAP + r"," + GAP + r"){31,}" + SIGNED + r"(?![\w.])"), "decimal"),
    (re.compile(r"\[\s*(?:" + BYTE + r"\s+){31,}" + BYTE + r"\s*\]"), "decimal"),
    (re.compile(r"(?:\\x[0-9A-Fa-f]{2}){32,}"), "escaped"),
    (re.compile(r"""(?<!\w)[bB](?:'(?:[^'\\\n]|\\.){24,}'|"(?:[^"\\\n]|\\.){24,}")"""), "bytes literal"),
]
LABELS = {"base64 lines": "base64", "hex lines": "hex", "separated hex": "hex", "dump": "hex"}
DUMP_LINE = re.compile(r"[0-9A-Fa-f]{7,8}(?:: ((?:[0-9A-Fa-f]{2,8} )*[0-9A-Fa-f]{2,8})(?:  .*)?"
                       r"|  ((?:[0-9A-Fa-f]{2} {1,2})*[0-9A-Fa-f]{2})(?: +\|.*\|)?)\r?")
JOINS = re.compile(r"""["'`]\s*(?:\\\r?\n\s*)?(?:[+,]\s*)?(?:[bBrRuUfFcC]{1,2})?["'`]|\\\r?\n[ \t]*|\\[nr]""")
PRINTABLE = re.compile(rb"[\x20-\x7e]{40,}")
B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
B58_VALUE = {c: i for i, c in enumerate(B58)}
B58_RUN = re.compile(r"(?<![A-Za-z0-9+/_-])[1-9A-HJ-NP-Za-km-z]{32,200}(?![A-Za-z0-9+/=_-])")

# An SSH key or certificate in base64, as authorized_keys and known_hosts lines hold it: it counts when it parses to
# its exact end. After a certificate's key come integers of 8 and 4 bytes and strings (0), in this order.
SSH_RUN = re.compile(r"(?<![A-Za-z0-9+/])AAAA[A-Za-z0-9+/]{20,}={0,2}")
CERT_TAIL = (8, 4, 0, 0, 8, 8, 0, 0, 0, 0, 0)
SSH_KEY, SSH_CERT = "an SSH public key", "an SSH certificate"
# Short Weierstrass curves y^2 = x^3 + ax + b modulo p: p, a, b, the generator's x and y, and the group's order.
CURVES = {
    "P-256": (2**256 - 2**224 + 2**192 + 2**96 - 1, -3,
              0x5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b,
              0x6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296,
              0x4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5,
              0xffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551),
    "P-384": (2**384 - 2**128 - 2**96 + 2**32 - 1, -3,
              int("b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f50"
                  "13875ac656398d8a2ed19d2a85c8edd3ec2aef", 16),
              int("aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082"
                  "542a385502f25dbf55296c3a545e3872760ab7", 16),
              int("3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5"
                  "f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f", 16),
              int("ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4"
                  "372ddf581a0db248b0a77aecec196accc52973", 16)),
    "P-521": (2**521 - 1, -3,
              int("51953eb9618e1c9a1f929a21a0b68540eea2da725b99b315f3b8b489918ef109e156193951"
                  "ec7e937b1652c0bd3bb1bf073573df883d2c34f1ef451fd46b503f00", 16),
              int("c6858e06b70404e9cd9e3ecb662395b4429c648139053fb521f828af606b4d3dbaa14b5e77"
                  "efe75928fe1dc127a2ffa8de3348b3c1856a429bf97e7e31c2e5bd66", 16),
              int("11839296a789a3bc0045c8a5fb42c7d1bd998f54449579b446817afbd17273e662c97ee729"
                  "95ef42640c550b9013fad0761353c7086a272c24088be94769fd16650", 16),
              2**521 - int("5ae79787c40d069948033feb708f65a2fc44a36477663b851449048e16ec79bf7", 16)),
    "secp256k1": (2**256 - 2**32 - 977, 0, 7,
                  0x79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798,
                  0x483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8,
                  2**256 - 0x14551231950b75fc4402da1732fc9bebf),
}
# Ed25519: the field's prime, the curve's d, the group's order and the square root of -1.
ED_P = 2**255 - 19
ED_D = -121665 * pow(121666, -1, ED_P) % ED_P
ED_L = 2**252 + 27742317777372353535851937790883648493
ED_I = pow(2, (ED_P - 1) // 4, ED_P)
ED_BASE_Y = 4 * pow(5, -1, ED_P) % ED_P
CONSTANTS = {v for p, a, b, gx, gy, n in CURVES.values() for v in (p, a % p, b, gx, gy, n)} | {ED_P, ED_D, ED_L, ED_BASE_Y}
POINT_SIZES = {n: name for name, (p, *_) in CURVES.items() for n in [(p.bit_length() + 7) // 8]}


def oid(dotted):
    """The DER body of an OBJECT IDENTIFIER, from its dotted form."""
    first, second, *rest = map(int, dotted.split("."))
    body = b""
    for n in (40 * first + second, *rest):
        part = bytes([n & 0x7F])
        while n > 0x7F:
            n >>= 7
            part = bytes([0x80 | (n & 0x7F)]) + part
        body += part
    return body


# Key algorithms: EC (and ECDH, ECMQV), RSA (and OAEP, PSS), DSA, X25519, X448, Ed25519 and Ed448; then ML-DSA,
# SLH-DSA and their pre-hash forms (signature algorithms 17 to 46), and ML-KEM (1 to 3).
KEY_OIDS = {oid(o) for o in ("1.2.840.10045.2.1", "1.3.132.1.12", "1.3.132.1.13", "1.2.840.113549.1.1.1",
                             "1.2.840.113549.1.1.7", "1.2.840.113549.1.1.10", "1.2.840.10040.4.1", "1.3.101.110",
                             "1.3.101.111", "1.3.101.112", "1.3.101.113")}
KEY_OIDS |= {oid(f"2.16.840.1.101.3.4.3.{n}") for n in range(17, 47)}
KEY_OIDS |= {oid(f"2.16.840.1.101.3.4.4.{n}") for n in (1, 2, 3)}
EC_KEY, ED25519_KEY = oid("1.2.840.10045.2.1"), oid("1.3.101.112")
CURVE_OIDS = {oid("1.2.840.10045.3.1.7"): "P-256", oid("1.3.132.0.34"): "P-384", oid("1.3.132.0.35"): "P-521",
              oid("1.3.132.0.10"): "secp256k1"}
# DER inside other bytes starts at a long form (30 81, 30 82), at a short SEC1 key (version 1, then 32, 48 or 66 bytes),
# or 2 to 7 bytes before the algorithm of a short key's SPKI or PKCS #8: an EC key, X25519, X448, Ed25519 or Ed448.
DER_START = re.compile(rb"\x30(?:[\x81\x82]|[\x25-\x7f]\x02\x01\x01\x04[\x20\x30\x42])")
ANCHORS = re.compile(rb"\x30[\x0e-\x16]\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06|\x30\x05\x06\x03\x2b\x65[\x6e-\x71]")

# Rust and TypeScript sources also get the literal rules: fixed bytes given to a key constructor or named as a key.
SOURCE = re.compile(r"\.(?:rs|ts|tsx|mts|cts|js|jsx|mjs|cjs)$")
RUST = re.compile(r"\.rs$")
IDENT = r"[A-Za-z_][A-Za-z0-9_]*"
PATH = IDENT + r"(?:\s*::\s*" + IDENT + r")*"
NUM = r"(?:0[xX][0-9A-Fa-f]{1,2}|[0-9]{1,3}|b'(?:[^'\\\n]|\\x[0-9A-Fa-f]{2}|\\.)')(?:_?u8)?"
CODE_GAP = r"(?:\s|//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/)*"
FILL = re.compile(r"(?<![\w.])(?:vec!\s*)?\[\s*(" + NUM + "|" + PATH + r")(?:\s+as\s+u8)?\s*;\s*([0-9]+|" + PATH + r")\s*\]")
TS_FILL = re.compile(r"\bnew\s+Uint8Array\(\s*([0-9]+)\s*\)\s*\.fill\(\s*(" + NUM + "|" + IDENT + r")\s*\)"
                     r"|\bBuffer\.alloc\(\s*([0-9]+)\s*,\s*(" + NUM + "|" + IDENT + r")\s*\)")
ARRAY = re.compile(r"(?<![\w.])(?:vec!\s*)?\[" + CODE_GAP + r"(?:" + NUM + CODE_GAP + r"," + CODE_GAP + r"){15,}" + NUM
                   + CODE_GAP + r",?" + CODE_GAP + r"\]")
HEX_TEXT = re.compile(r"""(?<![\w"'])(["'])(?:0[xX])?((?:[0-9A-Fa-f]{2}){16,})\1""")
HEX_PIECES = re.compile(r"""\bconcat!\s*[(\[{]\s*("[0-9A-Fa-fxX]*"(?:\s*,\s*"[0-9A-Fa-fxX]*")+)\s*,?\s*[)\]}]""")
# Base64 or base64url of 32, 48, 64 or 66 bytes.
BASE64_TEXT = re.compile(r"""(?<![\w"'`])b?r?(["'`])((?:[A-Za-z0-9+/]{43}=?|[A-Za-z0-9_-]{43}=?|"""
                         r"""[A-Za-z0-9+/]{64}|[A-Za-z0-9_-]{64}|(?:[A-Za-z0-9+/]{86}|[A-Za-z0-9_-]{86})(?:==)?|"""
                         r"""[A-Za-z0-9+/]{88}|[A-Za-z0-9_-]{88}))\1""")
BYTES_TEXT = re.compile(r"""(?<![\w])b"(?:[^"\\\n]|\\.){16,}?\"""")
# Counting seeds: an array made from its indexes, bytes made by adding an index, and a range of a key's size collected.
COUNTING = [
    (re.compile(r"\b(?:core|std)::array::from_fn\s*(?:::\s*<[^>]*>\s*)?\(\s*(?:move\s+)?\|\s*(\w+)\s*(?::\s*usize\s*)?\|"
                r"[^;\n]{0,60}?\b\1\b"), "from_fn"),
    (re.compile(r"\bwrapping_add\(\s*\(?\s*\w+\s+as\s+u8\b"), None),
    (re.compile(r"\(\s*([0-9]+)(?:_?u8|_?usize)?\s*\.\.(=?)\s*([0-9]+)(?:_?u8|_?usize)?\s*\)\s*\.\s*(?:collect|map|into_iter)\b"),
     "range"),
    (re.compile(r"\bUint8Array\.from\(\s*\{\s*length\s*:\s*([0-9]+)\s*\}\s*,\s*\(\s*\w*\s*,\s*(\w+)\s*\)\s*=>\s*\2\b"),
     "length"),
]
# A hash of fixed text or of a counter, which is the same in every run.
HASHED = re.compile(r"""\b(?:(?:Sha(?:224|256|384|512)|Keccak256)::digest|keccak256|sha256|blake3::hash)\s*\(\s*&?\s*"""
                    r"""(?:b?"[^"\n]*"(?:\.as_bytes\(\))?|\w+\.to_[bln]e_bytes\(\)|"""
                    r"""format!\("[^"\n]*"[^()\n]*\)(?:\.as_bytes\(\))?)\s*\)""")
ARRAY_TYPE = re.compile(r":\s*\[\s*u8\s*;\s*([0-9]+)\s*\]\s*=\s*$")
LOOP = re.compile(r"\bfor\s+(" + IDENT + r")\s+in\s+(?:\[([^\[\]]{0,200})\]|([0-9]+)(?:_?usize)?\s*\.\.(=?)\s*([0-9]+))")
CONST_NUM = re.compile(r"\b(?:const|static|let)\s+(" + IDENT + r")\s*(?::\s*(?:u8|u16|u32|u64|usize|i32|i64)\s*)?=\s*(" + NUM
                       + r"|[0-9]+)\s*;")
BIND = re.compile(r"\b(?:let|const|static|var)\s+(?:mut\s+)?(" + IDENT + r")\s*"
                  r"(?::(?:[^=;{}\[]|\[(?:[^\[\]{}=]|\[[^\[\]{}=]*\])*\]){0,120}?)?=(?![=>])")
FN_DEF = re.compile(r"\b(?:fn|function)\s+(" + IDENT + r")\s*(?:<[^{;]*?>)?\s*\(")
TOKENS_RS = re.compile(r"""//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/|(?<![\w])b?r(#*)"[\s\S]*?"\1|(?<![\w])b?"(?:[^"\\]|\\.)*"|"""
                       r"""'(?:[^'\\\n]|\\x[0-9A-Fa-f]{2}|\\u\{[0-9A-Fa-f]{1,6}\}|\\.)'|[()\[\]{}]""")
TOKENS_TS = re.compile(r"""//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/|"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'|`(?:[^`\\]|\\.)*`"""
                       r"""|[()\[\]{}]""")
END_TOKENS = re.compile(r"""//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/|"(?:[^"\\]|\\.)*"|[()\[\]{};]""")
ARG_TOKENS = re.compile(r"""//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/|"(?:[^"\\]|\\.)*"|`(?:[^`\\]|\\.)*`|"""
                        r"""(?:(?<=[(,={;])|(?<=move))\s*\|[^|\n]*\||[()\[\]{},;]""")
CLOSURE_RS = re.compile(r"(?:[(,={;]|\bmove)\s*(\|[^|\n]*\|)")
CLOSURE_TS = re.compile(r"=>")
ARG_NAME = re.compile(r"(?<![\w.:'\"])(" + IDENT + r")(?!\s*(?:\(|::|!|\w))")
CALL_NAME = re.compile(r"(?<![\w.])(" + IDENT + r")\s*(?:::\s*<[^()]*>\s*)?\(")
NAME_BEFORE = re.compile(r"""(?:\b(?:let|const|static|var|export)\s+(?:mut\s+)?)?\\?["']?([A-Za-z_][A-Za-z0-9_.-]*)\\?["']?\s*"""
                         r"""(?::\s*(?:&\s*)?(?:'static\s+)?(?:\[[^\]\n]*\]|[\w:<>]+)\s*)?(?<!:)[:=](?![:=])\s*"""
                         r"""(?:&\s*(?:mut\s+)?)?(?:[\w:.]*\s*(?:::\s*<[^>\n]*>)?\s*!?\s*[(\[]\s*&?\s*(?:mut\s+)?)*\\?["'`]?$""")
# A name beside its value: --private-key VALUE, ENV PRIVATE_KEY VALUE, env("PRIVATE_KEY", "VALUE"), a table's two cells.
NAME_BESIDE = re.compile(r"""(?:(?:^|\s)--?|\bENV\s+)([A-Za-z][A-Za-z0-9_-]*)\s+["']?$|"""
                         r"""[(,]\s*["']([A-Za-z_][A-Za-z0-9_.-]*)["']\s*,\s*["']$|"""
                         r"""\|\s*([A-Za-z][A-Za-z _-]{0,40}?)\s*\|\s*`?$""")
# The same inside a source's strings: an env line's name, a JSON member's, or the argument before the value.
NAME_IN_STRING = re.compile(r"""(?:["'`\s]|\\[nr])([A-Za-z_][A-Za-z0-9_]*)=$|"""
                            r"""\\["']([A-Za-z_][A-Za-z0-9_]*)\\["']\s*:\s*\\["']$|"""
                            r"""[(,]\s*["']([A-Za-z_][A-Za-z0-9_]*)["']\s*,\s*["'`]$""")
# The binding, field or member a value goes to, through calls: its name, then its type when written.
NAME_USE = re.compile(r"""(?:\b(?:let|const|static|var)\s+(?:mut\s+)?)?["']?([A-Za-z_][A-Za-z0-9_]*)["']?\s*"""
                      r"""(?::\s*(?:&\s*)?(?:'static\s+)?((?:\[[^\]\n]*\]|[\w:<>]+))\s*(?==))?(?<!:)[:=](?![:=])\s*"""
                      r"""(?:&\s*(?:mut\s+)?)?(?:[\w:.]+\s*(?:::\s*<[^>\n]*>)?\s*!?\s*[(\[]\s*&?\s*(?:mut\s+)?)*$""")
HEX_VALUE = re.compile(r"(?<![0-9A-Za-z_])(0[xX])?((?:[0-9A-Fa-f]{2}){32}|(?:[0-9A-Fa-f]{2}){48}|(?:[0-9A-Fa-f]{2}){64}"
                       r"|(?:[0-9A-Fa-f]{2}){66})(?![0-9A-Za-z_])")
# Sizes in bytes of the private keys and seeds that text names in another encoding than plain hex.
NAMED_SIZES = {32, 48, 64, 66}
KEYWORDS = {"if", "while", "for", "match", "return", "in", "fn", "let", "loop", "else", "move", "where", "as", "impl",
            "dyn", "mut", "ref", "unsafe", "async", "await", "break", "continue", "function", "typeof", "new", "struct",
            "enum", "use", "mod", "pub", "const", "static", "self", "Self", "super", "crate", "true", "false", "Some",
            "None", "Ok", "Err"}
PRIMITIVES = {"u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize", "bool", "char",
              "f32", "f64", "str", "_"}
# Words that make a call, type, binding or field one that takes or names a key, and words that make it one that does
# not; the methods and functions that make keys whatever their receiver.
KEY_WORDS = {"key", "keys", "keypair", "keypairs", "seed", "seeds", "secret", "secrets", "private", "priv", "privkey",
             "sk", "signer", "signers", "scalar", "mnemonic", "pkcs8", "sec1", "spki", "pubkey", "passphrase"}
NAME_KEY_WORDS = KEY_WORDS | {"public"}
PUBLIC_WORDS = {"verifying", "public", "pubkey", "point", "spki", "controller", "verifier"}
NOT_KEY_WORDS = {"hash", "hashes", "digest", "nonce", "nonces", "id", "ids", "cid", "tx", "txid", "address", "addr",
                 "signature", "signatures", "sig", "sigs", "node", "fingerprint", "namespace", "party", "contract",
                 "package", "cert", "certificate", "receipt", "store", "storage", "source", "config", "path", "file",
                 "cache", "map", "set", "list", "error", "info", "event", "command", "policy", "head", "entry", "log",
                 "transaction", "challenge", "request", "response", "label", "name", "idempotency", "sort", "index",
                 "lookup", "dedup", "partition", "row", "len", "size", "count", "prefix", "header", "kind", "type",
                 "oid", "checksum", "blob", "pin", "pins", "commitment", "salt", "topic", "selector", "block",
                 "subject", "update", "offset", "url", "env", "var", "column", "field", "multihash", "credential"}
# Data that is signed or hashed: such a name, or a function of such data with no key word, gets no key.
DATA_WORDS = {"message", "messages", "msg", "msgs", "payload", "preimage", "signable", "body", "text", "document",
              "canonical", "hashed"}
CONTEXT_NOT_KEY_WORDS = {"node"}
FN_NOT_KEY_WORDS = {"node", "cache", "idempotency", "sort", "map", "lookup", "dedup", "partition", "row", "index"}
SPECIFIC = dict.fromkeys(("from_seed", "try_from_seed", "from_pkcs8", "from_pkcs8_der", "from_pkcs8_pem",
                          "from_pkcs8_bytes", "from_sec1_der", "from_sec1_pem", "from_secret_bytes", "from_secret_scalar",
                          "from_private_key", "from_private_key_bytes", "from_private_key_der", "from_private_key_pem",
                          "keygen_from_seed", "from_keypair_bytes", "from_signing_key", "seal", "fromSeed",
                          "fromSecretKey", "fromPrivateKey", "fromPrivateKeyBytes", "keyPairFromSeed", "privateKeyFromSeed",
                          "createPrivateKey", "createPublicKey", "getPublicKey", "importKey"), False)
SPECIFIC.update(dict.fromkeys(("from_sec1_bytes", "from_encoded_point", "from_public_key_der"), True))
# Sizes in bytes of keys and seeds: symmetric keys, the curves' scalars and points, X448 and Ed448, then ML-DSA and
# ML-KEM keys and RSA moduli; fixed bytes of another size are no key.
KEY_SIZES = {16, 24, 28, 32, 33, 48, 49, 56, 57, 64, 65, 66, 67, 96, 97, 114, 128, 132, 133, 256, 384, 512, 800, 1184,
             1312, 1568, 1632, 1952, 2400, 2560, 2592, 3168, 4032, 4896}


def stop(message):
    """Ends the run with exit code 2, for a scan that cannot run; findings under --enforce end it with 1."""
    print(f"keys: {message}", file=sys.stderr)
    sys.exit(2)


def git(*args, data=None):
    done = subprocess.run(["git", *args], input=data, capture_output=True, check=False)
    if done.returncode != 0:
        stop(f"git {args[0]} failed: {done.stderr.decode(errors='replace').strip()}")
    return done.stdout


def b64decode(text, url=False):
    """The bytes of a base64 (or base64url) run, padded or not; None when it is not whole base64."""
    if isinstance(text, str):
        text = text.encode("ascii", "replace")
    text = text.rstrip(b"=")
    if len(text) % 4 == 1:
        return None
    if url:
        text = text.translate(bytes.maketrans(b"-_", b"+/"))
    try:
        return base64.b64decode(text + b"=" * (-len(text) % 4), validate=True)
    except binascii.Error:
        return None


def b58decode(text):
    """The bytes of a base58 run, its leading ones as zero bytes."""
    n = 0
    for c in text:
        n = n * 58 + B58_VALUE[c]
    body = n.to_bytes((n.bit_length() + 7) // 8, "big")
    return b"\0" * (len(text) - len(text.lstrip("1"))) + body


def element(data, i, end):
    """(tag, start, end) of the DER element at i that ends by `end`, or None."""
    if i + 2 > end or data[i] & 0x1F == 0x1F:
        return None
    tag, n, i = data[i], data[i + 1], i + 2
    if n & 0x80:
        k = n & 0x7F
        if not 1 <= k <= 4 or i + k > end:
            return None
        n, i = int.from_bytes(data[i:i + k], "big"), i + k
    return (tag, i, i + n) if i + n <= end else None


def elements(data, i, end):
    """The (tag, start, end) of the DER elements that fill data[i:end] exactly, or None."""
    kids = []
    while i < end:
        kid = element(data, i, end)
        if kid is None:
            return None
        kids.append(kid)
        i = kid[2]
    return kids


def sequence(data):
    """The elements of the one DER SEQUENCE that is all of `data`, if they fill it exactly; else None."""
    top = element(data, 0, len(data))
    if top is None or top[0] != 0x30 or top[2] != len(data):
        return None
    return elements(data, top[1], len(data))


def secret_or_certificate(data, kids):
    """Whether a DER SEQUENCE is a certificate, a private key (PKCS #8, SEC1, PKCS #1) or a store of them."""
    tags = [t for t, _, _ in kids]
    first = data[kids[0][1]:kids[0][2]]
    if tags in ([0x30, 0x30, 0x03], [0x30, 0x04]) or tags[:3] == [0x02, 0x30, 0x04] or tags[:2] == [0x06, 0xA0]:
        return True
    if tags[0] == 0x02 and first in (b"\x00", b"\x01") and (tags[1] == 0x04 or (len(tags) >= 6 and set(tags) == {0x02})):
        return True
    return tags[:2] == [0x02, 0x30] and first == b"\x03"


def public_key_info(data, kids):
    """Whether a DER SEQUENCE is a usable SubjectPublicKeyInfo: a key algorithm's identifier, then the key as a BIT
    STRING; an EC or Ed25519 key that is no point, its curve's generator or of small order is none."""
    if [t for t, _, _ in kids] != [0x30, 0x03]:
        return False
    (_, a, b), (_, c, d) = kids
    algorithm = elements(data, a, b)
    if not algorithm or len(algorithm) > 2 or algorithm[0][0] != 0x06:
        return False
    which = data[algorithm[0][1]:algorithm[0][2]]
    if which not in KEY_OIDS or d - c < 2 or data[c] != 0:
        return False
    key = data[c + 1:d]
    if dummy_bytes(key) or (len(set(key)) == 1 and key[0] in (0, 0xFF)):
        return False
    if which == EC_KEY and len(algorithm) == 2 and algorithm[1][0] == 0x06:
        curve = CURVE_OIDS.get(data[algorithm[1][1]:algorithm[1][2]])
        if curve:
            return bool(curve_point(key, curve))
    if which == ED25519_KEY:
        return len(key) == 32 and not ed_weak(key)
    return True


def rsa_public_key(kids):
    """Whether a DER SEQUENCE is an RSA public key (PKCS #1): a modulus of 1024 bits or more, then the exponent."""
    return [t for t, _, _ in kids] == [0x02, 0x02] and kids[0][2] - kids[0][1] >= 128 and 1 <= kids[1][2] - kids[1][1] <= 8


def der_kind(data, at):
    """What the DER SEQUENCE at `at` is, a certificate or private key or a public key, and where it ends; or None."""
    top = element(data, at, len(data))
    kids = elements(data, top[1], top[2]) if top and top[0] == 0x30 else None
    if not kids or len(kids) < 2:
        return None, at
    if secret_or_certificate(data, kids):
        return "a certificate or private key", top[2]
    if public_key_info(data, kids) or rsa_public_key(kids):
        return "a public key", top[2]
    return None, at


def embedded(data):
    """What a DER SEQUENCE inside other bytes is, a certificate or private key or a public key; None when none is."""
    for m in DER_START.finditer(data):
        kind, _ = der_kind(data, m.start())
        if kind:
            return kind
    for m in ANCHORS.finditer(data):
        for at in range(max(m.start() - 7, 0), m.start() - 1):
            kind, _ = der_kind(data, at) if data[at] == 0x30 else (None, at)
            if kind:
                return kind
    return None


def ssh_types():
    """{type name: (each key field's rule, whether a certificate)}, the names put together from their parts. A rule
    is (least size, most size or None, first bytes); a certificate's nonce comes before its key's fields."""
    point = {bits: (size, size, b"\x04") for bits, size in ((b"256", 65), (b"384", 97), (b"521", 133))}
    rsa, app = [(1, None, b""), (64, None, b"")], (0, None, b"")
    keys = {
        (b"ssh-", b"ed25519", b""): [(32, 32, b"")],
        (b"ssh-", b"ed448", b""): [(57, 57, b"")],
        (b"ssh-", b"rsa", b""): rsa,
        (b"rsa-sha2-", b"256", b""): rsa,
        (b"rsa-sha2-", b"512", b""): rsa,
        (b"ssh-", b"dss", b""): [(64, None, b""), (20, 33, b""), (1, None, b""), (1, None, b"")],
        (b"ssh-", b"mldsa44-ed25519", b""): [(1344, 1344, b"")],
        (b"ssh-", b"xmss", b"@openssh.com"): [(1, None, b"XMSS"), (64, 64, b"")],
        (b"sk-ssh-", b"ed25519", b"@openssh.com"): [(32, 32, b""), app],
    }
    for bits, rule in point.items():
        keys[(b"ecdsa-sha2-", b"nistp" + bits, b"")] = [(8, 8, b"nistp" + bits), rule]
    for head in (b"sk-", b"webauthn-sk-"):
        keys[(head + b"ecdsa-sha2-", b"nistp256", b"@openssh.com")] = [(8, 8, b"nistp256"), point[b"256"], app]
    types = {}
    for (head, body, tail), rules in keys.items():
        types[head + body + tail] = (rules, False)
        cert = b"-cert" if body == b"mldsa44-ed25519" else b"-cert-v01@openssh.com"
        types[head + body + cert] = ([(0, None, b"")] + rules, True)
    return types


SSH_TYPES = ssh_types()


def ssh_string(raw, at):
    """The SSH string at `at` and where it ends; (None, at) when `raw` ends first."""
    end = at + 4 + int.from_bytes(raw[at:at + 4], "big")
    if at + 4 > len(raw) or end > len(raw):
        return None, at
    return raw[at + 4:end], end


def ssh_blob(raw):
    """Which of an SSH public key or certificate `raw` is, exactly: a known type and each field's size; else None."""
    name, at = ssh_string(raw, 0)
    rules, cert = SSH_TYPES.get(name, (None, False))
    if rules is None:
        return None
    for least, most, start in rules:
        field, at = ssh_string(raw, at)
        if field is None or len(field) < least or (most is not None and len(field) > most) or not field.startswith(start):
            return None
    for width in CERT_TAIL if cert else ():
        if width:
            at += width
        else:
            field, at = ssh_string(raw, at)
            if field is None:
                return None
    return (SSH_CERT if cert else SSH_KEY) if at == len(raw) else None


def curve_point(raw, only=None):
    """The curves on which `raw` is a point, uncompressed (04, x, y), compressed (02 or 03, x) or bare (x, y), other
    than the generator; empty when it is none."""
    found = []
    for name, (p, a, b, gx, _, _) in CURVES.items():
        size = (p.bit_length() + 7) // 8
        if only and name != only:
            continue
        if (len(raw) == 2 * size + 1 and raw[0] == 4) or len(raw) == 2 * size:
            x, y = int.from_bytes(raw[-2 * size:-size], "big"), int.from_bytes(raw[-size:], "big")
            if x != gx and x < p and y < p and (y * y - x * x * x - a * x - b) % p == 0:
                found.append(name)
        elif len(raw) == size + 1 and raw[0] in (2, 3):
            x = int.from_bytes(raw[1:], "big")
            right = (x * x * x + a * x + b) % p
            if x != gx and x < p and (right == 0 or pow(right, (p - 1) // 2, p) == 1):
                found.append(name)
    return found


def ed_point(raw):
    """The Ed25519 point that 32 bytes encode, or None when they are not canonical or encode no point."""
    y = int.from_bytes(raw, "little") & ((1 << 255) - 1)
    if len(raw) != 32 or y >= ED_P:
        return None
    u, v = (y * y - 1) % ED_P, (ED_D * y * y + 1) % ED_P
    x = u * pow(v, 3, ED_P) * pow(u * pow(v, 7, ED_P), (ED_P - 5) // 8, ED_P) % ED_P
    if v * x * x % ED_P != u:
        x = x * ED_I % ED_P
        if v * x * x % ED_P != u:
            return None
    if x == 0 and raw[31] >> 7:
        return None
    return (ED_P - x if (x & 1) != raw[31] >> 7 else x), y


def ed_mul(n, point):
    """`n` times an Ed25519 point, by doublings and sums in projective coordinates."""
    def add(p, q):
        (x1, y1, z1), (x2, y2, z2) = p, q
        a, c, d = z1 * z2 % ED_P, x1 * x2 % ED_P, y1 * y2 % ED_P
        b, e = a * a % ED_P, ED_D * c * d % ED_P
        f, g = b - e, b + e
        return a * f * ((x1 + y1) * (x2 + y2) - c - d) % ED_P, a * g * (d + c) % ED_P, f * g % ED_P

    total, step = (0, 1, 1), (*point, 1)
    while n:
        if n & 1:
            total = add(total, step)
        step, n = add(step, step), n >> 1
    z = pow(total[2], -1, ED_P)
    return total[0] * z % ED_P, total[1] * z % ED_P


def ed_weak(raw):
    """Whether 32 bytes are no usable Ed25519 public key: not canonical, no point, of small order or the base point."""
    point = ed_point(raw)
    if point is None or point[1] == ED_BASE_Y:
        return True
    return ed_mul(8, point) == (0, 1)


def ed_pair(raw):
    """Whether 64 bytes are an Ed25519 seed and its public key, as NaCl, Solana and ed25519-dalek keep a key pair."""
    public = ed_point(raw[32:]) if len(raw) == 64 else None
    if public is None:
        return False
    scalar = int.from_bytes(hashlib.sha512(raw[:32]).digest()[:32], "little") & ((1 << 254) - 8) | (1 << 254)
    return ed_mul(scalar, ed_point(ED_BASE_Y.to_bytes(32, "little"))) == public


def dummy_bytes(raw):
    """Whether bytes are test-keys' stand-in, `dummy:<tag>/` repeated, which is no key."""
    if not raw.startswith(b"dummy:"):
        return False
    unit = raw[:raw.find(b"/") + 1] if b"/" in raw else raw
    return all(raw[i] == unit[i % len(unit)] for i in range(len(raw)))


def der_header(data, i, end, cut=True, depth=0):
    """Whether data[i:end] holds only DER identifiers, NULLs, small integers and SEQUENCEs of them, then at most one
    element cut short at its start (a BIT STRING at its unused-bits byte): the head of a key, without the key. No head
    nests more than 16 deep."""
    while i < end and depth <= 16:
        if i + 2 > end or data[i] & 0x1F == 0x1F:
            return False
        tag, n, j = data[i], data[i + 1], i + 2
        if n & 0x80:
            k = n & 0x7F
            if not 1 <= k <= 4 or j + k > end:
                return False
            n, j = int.from_bytes(data[j:j + k], "big"), j + k
        nested = tag in (0x30, 0x31) or 0xA0 <= tag <= 0xA3
        if j + n <= end:
            if not (tag in (0x05, 0x06) or (tag == 0x02 and n <= 2) or (nested and der_header(data, j, j + n, False, depth + 1))):
                return False
            i = j + n
        elif not cut:
            return False
        elif nested or tag == 0x04:
            return j == end or der_header(data, j, end, True, depth + 1)
        else:
            return tag == 0x03 and data[j:end] in (b"", b"\x00")
    return i >= end


def not_a_key(raw, public=False):
    """Whether fixed bytes cannot be a usable key: 00 or ff repeated, test-keys' stand-in, a key's DER head without the
    key, a curve's constant or a scalar out of every range; for a public key, also bytes that are no point of a curve."""
    if not raw or (len(set(raw)) == 1 and raw[0] in (0, 0xFF)) or dummy_bytes(raw):
        return True
    if raw[0] == 0x30 and der_header(raw, 0, len(raw)):
        return True
    big, little = int.from_bytes(raw, "big"), int.from_bytes(raw, "little")
    if big in CONSTANTS or little in CONSTANTS:
        return True
    orders = [n for p, _, _, _, _, n in CURVES.values() if (p.bit_length() + 7) // 8 == len(raw)]
    if orders and big >= max(orders):
        return True
    if public and len(raw) == 32:
        return ed_weak(raw)
    if public and (len(raw) - 1 in POINT_SIZES or (len(raw) - 1) // 2 in POINT_SIZES or len(raw) // 2 in POINT_SIZES):
        return not curve_point(raw)
    return False


def text_like(raw):
    """Whether `raw` is UTF-8 text: no control characters but tab and line ends."""
    try:
        raw.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return not re.search(rb"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]", raw)


def bytes_literal(text):
    """The bytes of a bytes literal, or None; Python's warning about an invalid escape would quote it, so none shows."""
    with warnings.catch_warnings():
        warnings.simplefilter("ignore")
        try:
            value = ast.literal_eval(text)
        except (ValueError, SyntaxError, MemoryError, RecursionError):
            return None
    return value if isinstance(value, bytes) else None


def decode(text, form):
    """The bytes of one encoded run, or None when it does not decode."""
    try:
        if form.startswith("base64"):
            return b64decode(re.sub(r"\s", "", text), url=form == "base64url")
        if form in ("hex", "hex lines", "separated hex"):
            return bytes.fromhex(re.sub(r"[\s:]", "", text))
        if form == "dump":
            lines = [DUMP_LINE.fullmatch(line) for line in text.splitlines()]
            return bytes.fromhex("".join(re.sub(r"\s", "", m.group(1) or m.group(2)) for m in lines if m))
        if form == "escaped":
            return bytes.fromhex(text.replace("\\x", ""))
        if form == "bytes literal":
            return bytes_literal(text) if "\\x" in text else None
        listed = re.sub(r"//[^\n]*|/\*.*?\*/|#[^\n]*|\(byte\)", " ", text, flags=re.S)
        if form == "0x":
            return bytes(int(n, 16) for n in re.findall(r"0[xX]([0-9A-Fa-f]{1,2})", listed))
        return bytes(int(n) & 0xFF for n in re.findall(r"(-?[0-9]+)(?:_?[iu]8)?", listed))
    except (ValueError, SyntaxError, MemoryError, RecursionError, UnicodeError):
        return None


def candidates(text, form):
    """A run, then a run of three lines or more without its last line and without its first: a word on the line after
    or before the key, such as a heredoc's end, may have joined it."""
    yield text
    if form in ("base64 lines", "hex lines") and text.count("\n") >= 2:
        yield text.rpartition("\n")[0]
        yield text.partition("\n")[2]


def root_record(raw):
    """Whether `raw` is a root seed record: SR01, a P-384 scalar, an ML-DSA-65 seed and the checksum of them all."""
    return len(raw) == 88 and raw.startswith(b"SR01") and hashlib.sha256(raw[:84]).digest()[:4] == raw[84:]


def sheets(text):
    """The offset of a root seed's sheet: the first of 3 or more lines whose check bytes hold."""
    held = [m.start() for m in SHEET_LINE.finditer(text) if hashlib.sha256(
        bytes([int(m.group(1))]) + bytes.fromhex(re.sub(r"\s", "", m.group(2)))).digest()[0] == int(m.group(3), 16)]
    return held[:1] if len(held) >= 3 else []


def decoded(raw, form, depth=0):
    """What one decoded run is, by the checks a file's bytes get: one finding, or None. Text of 40 bytes or more, and
    the printable runs of other bytes, go through every check a file's text gets."""
    label = LABELS.get(form, form if form in ("base64", "base64url", "hex", "base58") else "a byte array")
    kind, end = der_kind(raw, 0)
    if kind and end == len(raw):
        return f"{label} of {kind}"
    if OPENSSH_MAGIC in raw:
        return f"{label} of an OpenSSH private key"
    if root_record(raw):
        return f"{label} of a root seed record"
    what = ssh_blob(raw)
    if what:
        return what
    curves = curve_point(raw)
    if curves:
        return f"{label} of a {' or '.join(curves)} point (a public key)"
    if ed_pair(raw):
        return f"{label} of an Ed25519 key pair"
    if any(jwks(raw.decode("latin-1"))):
        return JWK_FOUND
    kind = embedded(raw)
    if kind:
        return f"{label} of {kind}"
    if depth == 0 and len(raw) >= 40:
        texts = [raw] if text_like(raw) else PRINTABLE.findall(raw)
        for text in texts:
            inner = text_findings(text.decode("utf-8", "replace"), depth=1)
            if inner:
                return f"{label} of {inner[0][1]}"
    return None


def joined(text):
    """`text` with split string literals joined, and the (offset in it, offset in `text`) of each piece."""
    pieces, out, size, at = [], [], 0, 0
    for m in JOINS.finditer(text):
        pieces.append((size, at))
        out.append(text[at:m.start()])
        size += m.start() - at
        at = m.end()
    pieces.append((size, at))
    out.append(text[at:])
    return "".join(out), pieces


def original(pieces, at):
    """Where offset `at` of joined text lies in the text it was joined from."""
    i = bisect.bisect_right(pieces, (at, float("inf"))) - 1
    start, source = pieces[max(i, 0)]
    return source + at - start


def encoded(text, depth=0, skip=(), named=False, source=None):
    """(offset, what) of the runs in `text`'s encodings that decode to a key, split literals joined too; with `named`,
    also of runs of a key's size that the text names as a key."""
    found = []
    whole, pieces = joined(text)
    for part, mapped in ((text, False), (whole, True)) if whole != text else ((text, False),):
        for pattern, form in ENCODED:
            for m in pattern.finditer(part):
                at = original(pieces, m.start()) if mapped else m.start()
                if any(a <= at < b for a, b in skip):
                    continue
                for run in candidates(m.group(0), form):
                    raw = decode(run, form)
                    what = decoded(raw, form, depth) if raw else None
                    if what is None and named and raw:
                        what = named_run(part, m.start(), m.end(), raw, form, source)
                    if what:
                        found.append((at, what))
                        break
    return found


def base58_runs(text, depth=0, taken=()):
    """(offset, what) of base58 runs of a key's size (32 or 64 bytes) or that decode to a key, but for runs that another
    encoding already reports at their offset `taken`."""
    for m in B58_RUN.finditer(text):
        run = m.group(0)
        if m.start() in taken or re.fullmatch(r"[0-9A-Fa-f]+", run) or not (
                re.search(r"[1-9]", run) and re.search(r"[A-Z]", run) and re.search(r"[a-z]", run)):
            continue
        raw = b58decode(run)
        if len(raw) in (32, 64):
            if not not_a_key(raw):
                yield m.start(), f"base58 of {len(raw)} bytes, a key{' pair' if len(raw) == 64 else ''}'s size"
        elif len(raw) > 64:
            what = decoded(raw, "base58", 1)
            if what:
                yield m.start(), what


def words(name):
    """The lower-case words of an identifier, split at underscores, dashes, dots and case changes."""
    return {w.lower() for w in re.findall(r"[A-Z]+(?![a-z])|[A-Z]?[a-z]+|[0-9]+", name)}


def other_data(w):
    """The words among `w` that make a name one of data that is no key; in a party's key, `party` is not one."""
    return w & (NOT_KEY_WORDS | DATA_WORDS) - ({"party"} if w & KEY_WORDS else set())


def named_as_key(prefix):
    """Whether the text before a value on its line names it as a key: a binding, field or setting whose name has a key
    word and no word of other data, outside a node seed's record."""
    tail = prefix[-200:]
    m = NAME_BEFORE.search(tail) or NAME_BESIDE.search(tail)
    if not m:
        return False
    w = words(m.group(m.lastindex))
    around = set().union(*(words(n) for n in re.findall(IDENT, tail[:m.start()])))
    return bool(w & NAME_KEY_WORDS) and not other_data(w) and not around & CONTEXT_NOT_KEY_WORDS


def plain(run):
    """Whether a run of base64 characters is hex, or words as a label, a path or a placeholder has them."""
    return bool(re.fullmatch(r"[0-9A-Fa-f]+", run)) or all(
        re.fullmatch(r"(?:[A-Z]?[a-z]+)?[0-9]*|[A-Z0-9]+", word) for word in re.split(r"[_/+-]", run.rstrip("=")))


def names_value(text, start, end, source=None):
    """Whether the line of the value text[start:end], or of the bracket that opens its list, names it as a key; an
    unquoted value after a colon ends its line, but for a comment. In a source, a name inside its strings counts."""
    before = text[max(0, start - 200):start]
    if source:
        m = NAME_IN_STRING.search(before)
        w = words(m.group(m.lastindex)) if m else set()
        return bool(w & NAME_KEY_WORDS) and not other_data(w)
    opened = before.rstrip()
    before = (opened if opened.endswith(("[", "(")) else before).rpartition("\n")[2]
    after = text[end:end + 80].partition("\n")[0].strip()
    return named_as_key(before) and not (before.rstrip().endswith(":") and after and not after.startswith("#"))


def named_run(text, start, end, raw, form, source=None):
    """What a run that decodes to `raw` is when its text names it as a key, else None; plain hex has its own rule."""
    if (len(raw) not in NAMED_SIZES or form == "hex" or (form in ("base64", "base64url") and plain(text[start:end]))
            or not names_value(text, start, end, source) or not_a_key(raw)):
        return None
    return f"{LABELS.get(form, form if form in ('base64', 'base64url') else 'a byte array')} named as a key"


def hex_named(text, source=None):
    """(offset, what) of 0x and 64 hex digits, and of quoted or assigned hex of a key's size, named as a key."""
    for m in HEX_VALUE.finditer(text):
        start = m.start()
        named = (named_as_key(text[text.rfind("\n", 0, start) + 1:start]) if m.group(1) and not source
                 else names_value(text, start, m.end(), source))
        if not named or not_a_key(bytes.fromhex(m.group(2))):
            continue
        short = m.group(1) and len(m.group(2)) == 64
        yield start, "0x and 64 hex digits named as a key" if short else "hex named as a key"


def jwks(text):
    """Offsets of the JSON Web Keys in `text` that hold key bytes."""
    for m in JWK.finditer(text):
        start, end = text.rfind("{", 0, m.start()), text.find("}", m.end())
        if JWK_VALUE.search(text, max(start, 0), end if end >= 0 else len(text)):
            yield m.start()


def text_findings(text, source=None, depth=0):
    """(offset, what) of each key form in `text` by its content; `source` ('rs' or 'ts') adds the literal rules."""
    found, skip = [], []
    for m in ARMOR.finditer(text):
        body = PEM_BODY.match(text, PEM_HEADERS.match(text, m.end()).end())
        inner = PGP_CHECKSUM.sub("", PEM_GAPS.sub("", body.group(0)))
        if len(inner.rstrip("=")) >= 40 and b64decode(inner) is not None:
            found.append((m.start(), PEM_FOUND))
            skip.append((m.start(), body.end()))
    for pattern, what in MARKS:
        found += [(m.start(), what) for m in pattern.finditer(text)]
    found += [(at, JWK_FOUND) for at in jwks(text)]
    found += [(at, "a root seed's sheet") for at in sheets(text)]
    found += encoded(text, depth, skip, True, source)
    for m in SSH_RUN.finditer(text):
        raw = b64decode(m.group(0))
        what = ssh_blob(raw) if raw else None
        if what:
            found.append((m.start(), what))
    found += list(base58_runs(text, depth, {at for at, _ in found}))
    found += list(hex_named(text, source))
    if source:
        found += source_findings(text, source == "rs")
    return found


class Lines:
    """Line numbers and texts of a text, by offset."""

    def __init__(self, text):
        self.text = text
        self.ends = [m.start() for m in re.finditer("\n", text)]

    def number(self, at):
        return bisect.bisect_left(self.ends, at) + 1

    def line(self, number):
        start = self.ends[number - 2] + 1 if number > 1 else 0
        end = self.ends[number - 1] if number - 1 < len(self.ends) else len(self.text)
        return self.text[start:end].rstrip("\r")


def num_value(token, consts, depth=0):
    """The integer a byte literal or a known constant stands for, or None."""
    t = re.sub(r"_?u8$", "", token)
    try:
        if t[:2] in ("0x", "0X"):
            return int(t, 16)
        if t.isdigit():
            return int(t)
        if t.startswith("b'"):
            value = bytes_literal(t)
            return value[0] if value and len(value) == 1 else None
    except ValueError:
        return None
    if t in consts and depth < 3:
        return num_value(consts[t], consts, depth + 1)
    return None


def loop_sizes(text, name, before):
    """The values that the nearest loop before offset `before` gives `name`, when it lists or counts them; else None."""
    found = None
    for m in LOOP.finditer(text, max(0, before - 600), before):
        if m.group(1) == name:
            found = m
    if found is None:
        return None
    if found.group(2) is not None:
        items = [t.strip() for t in found.group(2).split(",") if t.strip()]
        values = [re.fullmatch(r"([0-9]+)(?:_?usize|_?u[0-9]+)?", t) for t in items]
        return [int(v.group(1)) for v in values] if values and None not in values else None
    low, high = int(found.group(3)), int(found.group(5))
    return list(range(low, min(high + (1 if found.group(4) else 0), low + 5000)))


def source_literals(text, consts):
    """[start, end, what, bytes or None] of each fixed run of bytes of a key's size in a source: fills, byte arrays, hex
    and byte strings, and counting seeds; None stands for bytes the source does not spell out."""
    found = []
    for m in FILL.finditer(text):
        token, count = re.sub(r"\s+", "", m.group(1)), re.sub(r"\s+", "", m.group(2))
        last = token.rpartition("::")[2]
        if (last in PRIMITIVES or re.match(r"[A-Z][a-z]", last)
                or words(count.rpartition("::")[2]) & (NOT_KEY_WORDS - {"len", "size", "count"})):
            continue
        value = num_value(token, consts)
        if value is not None and (value > 255 or value in (0, 255)):
            continue
        size = int(count) if count.isdigit() else num_value(count, consts)
        sizes = [size] if size is not None else loop_sizes(text, count, m.start())
        if sizes is not None and not any(n in KEY_SIZES for n in sizes):
            continue
        raw = bytes([value]) * size if value is not None and size is not None else None
        found.append([m.start(), m.end(), "a fill", raw])
    for m in TS_FILL.finditer(text):
        size, token = (m.group(1), m.group(2)) if m.group(1) else (m.group(3), m.group(4))
        value = num_value(token, consts)
        if int(size) in KEY_SIZES and (value is None or 0 < value < 255):
            found.append([m.start(), m.end(), "a fill", bytes([value]) * int(size) if value is not None else None])
    for m in ARRAY.finditer(text):
        values = [num_value(t, consts) for t in re.findall(NUM, re.sub(r"//[^\n]*|/\*.*?\*/", " ", m.group(0), flags=re.S))]
        if None not in values and max(values) <= 255 and len(values) in KEY_SIZES:
            found.append([m.start(), m.end(), "a byte array", bytes(values)])
    for m in HEX_TEXT.finditer(text):
        raw = bytes.fromhex(m.group(2))
        if len(raw) in KEY_SIZES:
            found.append([m.start(), m.end(), "hex", raw])
    for m in HEX_PIECES.finditer(text):
        digits = re.sub(r"^0[xX]", "", "".join(re.findall(r'"([^"]*)"', m.group(1))))
        if len(digits) % 2 == 0 and len(digits) // 2 in KEY_SIZES and re.fullmatch(r"[0-9A-Fa-f]+", digits):
            found.append([m.start(), m.end(), "hex", bytes.fromhex(digits)])
    for m in BASE64_TEXT.finditer(text):
        raw = b64decode(m.group(2), url=True)
        if raw and not plain(m.group(2)):
            found.append([m.start(), m.end(), "base64", raw])
    for m in BYTES_TEXT.finditer(text):
        raw = bytes_literal(m.group(0))
        if raw and len(raw) in KEY_SIZES and not (text_like(raw) and b"\n" in raw):
            found.append([m.start(), m.end(), "a bytes literal", raw])
    for pattern, how in COUNTING:
        for m in pattern.finditer(text):
            size = None
            if how == "range":
                size = int(m.group(3)) - int(m.group(1)) + (1 if m.group(2) else 0)
            elif how == "length":
                size = int(m.group(1))
            elif how == "from_fn":
                typed = ARRAY_TYPE.search(text, text.rfind("\n", 0, m.start()) + 1, m.start())
                size = int(typed.group(1)) if typed else None
            if size is None or size in KEY_SIZES:
                found.append([m.start(), m.end(), "a counting seed", None])
    found += [[m.start(), m.end(), "a hash of fixed text or a counter", None] for m in HASHED.finditer(text)]
    found.sort(key=lambda lit: lit[:3])
    return found


def structure(text, rust):
    """The bracket pairs of a source outside its strings and comments, [open, close, bracket], and its strings' spans."""
    nodes, stack, strings = [], [], []
    for m in (TOKENS_RS if rust else TOKENS_TS).finditer(text):
        token = m.group(0)
        if token in ("(", "[", "{"):
            node = [m.start(), len(text), token]
            nodes.append(node)
            stack.append(node)
        elif token in (")", "]", "}"):
            if stack:
                stack.pop()[1] = m.start()
        elif token[0] in "\"`br" or (token[0] == "'" and not rust):
            strings.append((m.start(), m.end()))
    return nodes, strings


HEADS = re.compile(r"(?<!\w)(?P<path>" + PATH + r")\s*(?:::\s*<[^()]*?>\s*)?(?P<bang>!)?\s*(?P<open>[({])")


def heads(text):
    """{offset of an opening parenthesis or brace: what it belongs to}: ('call', path, method, macro) for a call,
    ('struct', path) for a struct literal, ('def',) for a function's parameters; brackets of others are absent."""
    out = {}
    for m in HEADS.finditer(text):
        path = re.split(r"\s*::\s*", m.group("path"))
        before = text[max(0, m.start() - 40):m.start()].rstrip()
        if m.group("open") == "(":
            if len(path) == 1 and path[0] in KEYWORDS:
                continue
            if re.search(r"\b(?:fn|function)$", before):
                out[m.start("open")] = ("def",)
            else:
                out[m.start("open")] = ("call", path, before.endswith("."), bool(m.group("bang")))
        elif path[-1][:1].isupper() and not m.group("bang") and not re.search(
                r"\b(?:struct|enum|impl|trait|union|mod|for|where|dyn|fn|->)\s*(?:<[^>]*>)?\s*$|[>:]$", before):
            out[m.start("open")] = ("struct", path)
    return out


def verdict(what):
    """('key', public, by its type) when a call or struct literal makes a key of the bytes given to it, ('other',) when
    it makes data that is no key, None when it only passes them on."""
    if what is None or what[0] == "def" or (what[0] == "call" and what[3]):
        return None
    path = what[1]
    if what[0] == "call" and path[-1] in SPECIFIC:
        return ("key", SPECIFIC[path[-1]], False)
    for segment in reversed(path):
        if segment[:1].isupper():
            w = words(segment)
            if other_data(w) & NOT_KEY_WORDS:
                return ("other",)
            if w & KEY_WORDS:
                return ("key", bool(w & PUBLIC_WORDS), True)
            if w & DATA_WORDS:
                return ("other",)
    if what[0] == "struct":
        return None
    w = words(path[-1])
    if w & FN_NOT_KEY_WORDS:
        return ("other",)
    if w & KEY_WORDS:
        return ("key", bool(w & PUBLIC_WORDS), False)
    if w & (NOT_KEY_WORDS | DATA_WORDS):
        return ("other",)
    if len(path) >= 2 and not path[-2][:1].isupper():
        w = words(path[-2])
        if w & KEY_WORDS and not w & (NOT_KEY_WORDS | DATA_WORDS | FN_NOT_KEY_WORDS):
            return ("key", bool(w & PUBLIC_WORDS), False)
    return None


def signs(what):
    """Whether a call is a free function named sign or sign_*, whose first argument is the key."""
    return bool(what and what[0] == "call" and not what[2] and not what[3]
                and (what[1][-1] == "sign" or what[1][-1].startswith("sign_")))


def argument_end(text, start, limit):
    """Where the argument that `start` lies in ends: at a ',' or ';' outside its brackets, or at a closing bracket."""
    depth = 0
    for m in ARG_TOKENS.finditer(text, start, limit):
        token = m.group(0)
        if token in ("(", "[", "{"):
            depth += 1
        elif token in (")", "]", "}"):
            depth -= 1
            if depth < 0:
                return m.start()
        elif token in (",", ";") and depth == 0:
            return m.start()
    return limit


def first_argument(text, node, at):
    """Whether offset `at` lies in the first argument of the call whose parentheses are `node`."""
    return at < argument_end(text, node[0] + 1, node[1])


def expression_end(text, start):
    """Where the expression that starts at `start` ends: at a ';' or a closing bracket outside its own brackets."""
    depth = 0
    for m in END_TOKENS.finditer(text, start, min(len(text), start + 6000)):
        token = m.group(0)
        if token in ("(", "[", "{"):
            depth += 1
        elif token in (")", "]", "}"):
            depth -= 1
            if depth < 0:
                return m.start()
        elif token == ";" and depth == 0:
            return m.start()
    return min(len(text), start + 6000)


def name_verdict(text, start, pattern):
    """('other',) when the binding, field or member that the value at `start` goes to is named or typed as data that is
    no key, ('key', False, False) when it is named as a key, else None."""
    m = pattern.search(text, max(text.rfind("\n", 0, start) + 1, start - 200), start)
    if not m:
        return None
    w, t = words(m.group(1)), words(m.group(2) or "")
    if other_data(w | t):
        return ("other",)
    return ("key", False, False) if w & NAME_KEY_WORDS else None


def inside(spans, at):
    return any(a <= at < b for a, b in spans)


class Source:
    """A Rust or TypeScript source's literals, brackets, bindings and functions, for the literal rules."""

    def __init__(self, text, rust):
        self.text = text
        self.rust = rust
        self.consts = {m.group(1): m.group(2) for m in CONST_NUM.finditer(text)}
        self.literals = source_literals(text, self.consts)
        self.starts = [lit[0] for lit in self.literals]
        self.nodes, strings = structure(text, rust)
        self.node_starts = [node[0] for node in self.nodes]
        self.opens = {node[0]: node for node in self.nodes}
        self.string_starts = [s for s, _ in strings]
        self.string_ends = [e for _, e in strings]
        self.owners = heads(text)
        self.events = sorted([(n[0], 1, i) for i, n in enumerate(self.nodes)] + [(n[1], 0, i) for i, n in enumerate(self.nodes)])
        binds = list(BIND.finditer(text))
        around = self.chains_at([m.start() for m in binds])
        self.bindings = {}
        for m in binds:
            block = next((n for n in reversed(around[m.start()]) if n[2] == "{"), None)
            scope = (block[0], block[1]) if block else (0, len(text))
            item = m.group(0).startswith(("const", "static"))
            self.bindings.setdefault(m.group(1), []).append((m.start(), m.end(), scope, item))
        self.functions = {}
        for m in FN_DEF.finditer(text):
            self.functions.setdefault(m.group(1), m.end() - 1)

    def owner_of(self, node):
        return self.owners.get(node[0])

    def in_string(self, at):
        i = bisect.bisect_right(self.string_starts, at) - 1
        return i >= 0 and self.string_starts[i] < at < self.string_ends[i]

    def literals_in(self, start, end):
        i = bisect.bisect_left(self.starts, start)
        while i < len(self.literals) and self.literals[i][0] < end:
            yield self.literals[i]
            i += 1

    def chains_at(self, offsets):
        """{offset: the brackets around it, outermost first}; a bracket that opens at the offset is not around it."""
        out, stack, wanted, i = {}, [], sorted(set(offsets)), 0
        for at, opening, k in self.events:
            while i < len(wanted) and wanted[i] <= at:
                out[wanted[i]] = list(stack)
                i += 1
            node = self.nodes[k]
            if opening:
                stack.append(node)
            elif stack and stack[-1] is node:
                stack.pop()
            elif node in stack:
                stack.remove(node)
        for offset in wanted[i:]:
            out[offset] = list(stack)
        return out

    def body(self, name):
        """The span of a function's body when this source defines it, else None."""
        at = self.functions.get(name)
        params = self.opens.get(at)
        if params is None:
            return None
        rest = self.text[params[1]:params[1] + 400]
        brace = rest.find("{")
        head = rest[:brace]
        for _ in range(4):
            head = re.sub(r"\[[^\[\]]*\]|<[^<>]*>|\([^()]*\)", "", head)
        if brace < 0 or ";" in head:
            return None
        node = self.opens.get(params[1] + brace)
        return (node[0], node[1]) if node else None

    def binding(self, name, before):
        """The span of the value bound to `name` in scope at offset `before`: the nearest binding before it in a block
        around it, else an item of such a block."""
        earlier = later = None
        for start, end, scope, item in self.bindings.get(name, ()):
            if scope[0] <= before <= scope[1]:
                if start < before:
                    earlier = end
                elif item and later is None:
                    later = end
        value = earlier if earlier is not None else later
        return None if value is None else (value, expression_end(self.text, value))

    def opaque(self, start, end):
        """Spans in text[start:end] whose values a call around them does not get as they are: closures, and the
        brackets of calls and struct literals that make other data of what they get."""
        spans = []
        i = bisect.bisect_left(self.node_starts, start)
        while i < len(self.nodes) and self.nodes[i][0] < end:
            node = self.nodes[i]
            if node[2] != "[" and verdict(self.owner_of(node)) == ("other",):
                spans.append((node[0], node[1]))
            i += 1
        for m in (CLOSURE_RS if self.rust else CLOSURE_TS).finditer(self.text, start, end):
            spans.append((m.start(m.lastindex or 0), argument_end(self.text, m.end(), end)))
        return spans

    def used_as_data(self, start):
        """Whether the binding on the line of offset `start` is used, and each use gives it to data that is no key,
        such as a transaction node's seed."""
        line_start = self.text.rfind("\n", 0, start) + 1
        bound = [m for m in BIND.finditer(self.text, line_start, start)]
        if not bound:
            return False
        name, own = bound[-1].group(1), bound[-1].span()
        uses = [m.start() for m in re.finditer(r"(?<![\w.])" + re.escape(name) + r"\b", self.text)
                if not own[0] <= m.start() < own[1] and not self.in_string(m.start())]
        if not uses:
            return False
        chains = self.chains_at(uses)
        return all((decide(self, u, chains[u]) or (None,))[0] == "other" for u in uses)


def decide(src, start, chain):
    """('key', public, by type), ('other',) or None for a value at `start`: the first call or struct literal around it up
    to its statement, innermost first (a field's name before its struct's, a node's record no key); else ('other', 'by
    name') for the name of other data."""
    text = src.text
    for node in reversed(chain):
        if node[2] == "[":
            continue
        told = src.owner_of(node)
        if told is None and node[2] == "{" and ";" in text[node[0]:start]:
            break
        if node[2] == "(" and signs(told):
            return ("key", False, False) if first_argument(text, node, start) else ("other",)
        v = verdict(told)
        if told and told[0] == "struct":
            if words(told[1][-1]) & CONTEXT_NOT_KEY_WORDS:
                return ("other",)
            named = name_verdict(text, start, NAME_USE)
            if named is not None:
                return named if named == ("other",) else None
        if v and v[0] == "key" and v[2] and node[2] == "(" and not first_argument(text, node, start):
            return ("other",)
        if v is not None:
            return v
    return ("other", "by name") if name_verdict(text, start, NAME_USE) == ("other",) else None


def source_findings(text, rust):
    """(offset, what) of fixed bytes that a source gives to a key constructor or function, or names as a key."""
    src = Source(text, rust)
    if not src.literals:
        return []
    flagged, chains = {}, src.chains_at(src.starts)
    decided = {lit[0]: decide(src, lit[0], chains.get(lit[0], [])) for lit in src.literals}
    for start, _, what, raw in src.literals:
        v = decided[start]
        if v and v[0] == "key" and (raw is None or not not_a_key(raw, v[1])):
            flagged[start] = f"{what} passed to a key constructor"
    # Values bound to a name, or made by a function of this source, and given to a key constructor through them.
    for node in src.nodes:
        if node[2] != "(":
            continue
        told = src.owner_of(node)
        v = ("key", False, True) if signs(told) else verdict(told)
        if v and v[0] == "key":
            end = argument_end(text, node[0] + 1, node[1]) if v[2] else node[1]
            resolve(src, node[0] + 1, end, v[1], flagged, decided, 0, set(), v[2])
    for start, _, what, raw in src.literals:
        if start in flagged or decided[start] is not None:
            continue
        line_start = text.rfind("\n", 0, start) + 1
        if named_as_key(text[line_start:start]) and (raw is None or not not_a_key(raw)) and not src.used_as_data(start):
            flagged[start] = f"{what} named as a key"
    return sorted(flagged.items())


def resolve(src, start, end, public, flagged, decided, depth, seen, typed=False):
    """Marks the literals that the names and calls in text[start:end] stand for, as given to a key constructor; what a
    key type gets, `typed`, is a key under any name."""
    if depth > 3:
        return
    text, skip = src.text, src.opaque(start, end)
    for m in ARG_NAME.finditer(text, start, end):
        name = m.group(1)
        if (name in KEYWORDS or name in PRIMITIVES or re.match(r"[A-Z][a-z]", name) or src.in_string(m.start())
                or (other_data(words(name)) and not typed) or inside(skip, m.start())):
            continue
        span = src.binding(name, m.start())
        if span is None or ("b", span) in seen:
            continue
        seen.add(("b", span))
        mark(src, span, public, flagged, decided, typed)
        resolve(src, span[0], span[1], public, flagged, decided, depth + 1, seen)
    for m in CALL_NAME.finditer(text, start, end):
        name = m.group(1)
        if name in KEYWORDS or inside(skip, m.start()) or verdict(("call", [name], False, False)) == ("other",):
            continue
        span = src.body(name)
        if span is None or span[1] - span[0] > 2000 or ("f", span) in seen:
            continue
        seen.add(("f", span))
        mark(src, span, public, flagged, decided)
        resolve(src, span[0], span[1], public, flagged, decided, depth + 1, seen)


def mark(src, span, public, flagged, decided, typed=False):
    """Flags the literals in a span that a key constructor gets through a name, unless they make other data; what a key
    type gets is a key whatever the binding's name says."""
    for start, _, what, raw in src.literals_in(*span):
        told = decided.get(start)
        if told == ("other",) or (told == ("other", "by name") and not typed):
            continue
        if raw is None or not not_a_key(raw, public):
            flagged.setdefault(start, f"{what} passed to a key constructor")


def file_findings(path, data):
    """(line, what) of each key form in a file, by its name and its content."""
    text = data.decode("utf-8", "surrogateescape")
    lines = Lines(text)
    found = {(1, NAMED)} if NAMES.search(path) else set()
    source = ("rs" if RUST.search(path) else "ts") if SOURCE.search(path) else None
    for at, what in text_findings(text, source):
        found.add((lines.number(at), what))
    if not text_like(data[:65536]):
        kids = sequence(data)
        if kids and len(kids) >= 2 and len(data) >= 40:
            found.add((1, "DER, as key and certificate files are"))
        if OPENSSH_MAGIC in data:
            found.add((1, "an OpenSSH private key"))
        kind = embedded(data) if not found else None
        if kind:
            found.add((1, f"DER of {kind}, inside other bytes"))
    return sorted(found), lines


def sha256(text):
    return hashlib.sha256(text.encode("utf-8", "surrogateescape")).hexdigest()


def load_allowed(path):
    """The allow-list's entries: {'path', 'line_sha256' or 'file_sha256', 'reason'}; exits 2 when it is not valid."""
    try:
        import tomllib
    except ImportError:
        stop("python3 3.11 or newer is needed (tomllib)")
    try:
        with open(path, "rb") as f:
            entries = tomllib.load(f).get("allow", [])
    except FileNotFoundError:
        return []
    except (OSError, tomllib.TOMLDecodeError) as e:
        stop(f"cannot read {path}: {e}")
    for i, entry in enumerate(entries, 1):
        hashes = [k for k in ("line_sha256", "file_sha256") if k in entry]
        if (set(entry) - {"path", "line_sha256", "file_sha256", "reason"} or len(hashes) != 1
                or not isinstance(entry.get("path"), str) or not str(entry.get("reason", "")).strip()
                or not re.fullmatch(r"[0-9a-f]{64}", str(entry[hashes[0]]))):
            stop(f"{path}: entry {i} needs path, a reason and one of line_sha256 or file_sha256 (64 hex)")
    return entries


class Allowed:
    """The allow-list, by path: line hashes and file hashes, and which entries matched a finding."""

    def __init__(self, entries):
        self.entries = entries
        self.used = set()
        self.by_path = {}
        for i, entry in enumerate(entries):
            self.by_path.setdefault(entry["path"], []).append(i)

    def match(self, path, line_text, file_hash):
        for i in self.by_path.get(path, ()):
            entry = self.entries[i]
            if entry.get("file_sha256") == file_hash or entry.get("line_sha256") == sha256(line_text):
                self.used.add(i)
                return True
        return False

    def unused(self):
        return [self.entries[i] for i in range(len(self.entries)) if i not in self.used]


def object_info(ids):
    """{object id: (type, size)} through git cat-file --batch-check."""
    info = {}
    if not ids:
        return info
    out = git("cat-file", "--batch-check=%(objectname) %(objecttype) %(objectsize)", data=b"".join(i + b"\n" for i in ids))
    for line in out.splitlines():
        fields = line.split(b" ")
        if len(fields) != 3 or not fields[2].isdigit():
            stop(f"git cannot read the object {fields[0].decode(errors='replace')}")
        info[fields[0]] = (fields[1], int(fields[2]))
    return info


def read_objects(ids):
    """(object id, data) of each object, streamed from one git cat-file --batch."""
    if not ids:
        return
    with tempfile.TemporaryFile() as asked:
        asked.write(b"".join(i + b"\n" for i in ids))
        asked.seek(0)
        with subprocess.Popen(["git", "cat-file", "--batch"], stdin=asked, stdout=subprocess.PIPE) as reader:
            for _ in ids:
                head = reader.stdout.readline().split(b" ")
                if len(head) != 3 or not head[2].strip().isdigit():
                    stop("git cat-file --batch did not give an object")
                size = int(head[2])
                data = reader.stdout.read(size)
                if len(data) != size or reader.stdout.read(1) != b"\n":
                    stop(f"git cat-file --batch cut {head[0].decode(errors='replace')} short")
                yield head[0], data


def work_tree(path):
    """What git add would read at `path`: a file's bytes or a link's target, without following links or opening
    anything else; None when there is nothing to read. Raises OverflowError past MAX_SCAN."""
    try:
        st = os.lstat(path)
    except (FileNotFoundError, NotADirectoryError):
        return None
    if stat.S_ISLNK(st.st_mode):
        return os.fsencode(os.readlink(path))
    if not stat.S_ISREG(st.st_mode):
        return None
    if st.st_size > MAX_SCAN:
        raise OverflowError
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as f:
        if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
            return None
        data = f.read(MAX_SCAN + 1)
    if len(data) > MAX_SCAN:
        raise OverflowError
    return data


def tree_blobs(spec):
    """{path: blob id} of the files and links in a tree, from git ls-tree or git ls-files --stage output."""
    blobs = {}
    for record in spec.split(b"\0"):
        if record:
            meta, _, path = record.partition(b"\t")
            fields = meta.split(b" ")
            if fields[0] != b"160000" and len(fields) == 3 and fields[1] not in (b"commit", b"tree"):
                blobs[os.fsdecode(path)] = fields[2] if fields[1] == b"blob" else fields[1]
    return blobs


def findings_of(job):
    """[(line, what, the line's text)] of one file's findings, by its path and bytes; workers run it. A file that the
    scan cannot read to its end is a finding of its own, and the others' findings still show."""
    path, data = job
    try:
        items, lines = file_findings(path, data)
    except Exception as e:
        return [(0, f"cannot be scanned ({type(e).__name__})", "")]
    return [(line, what, lines.line(line) if line else "") for line, what in items]


class Workers:
    """Worker processes that run findings_of, half the CPUs and at most 8; none when they cannot start."""

    def __init__(self):
        count = min(8, (os.cpu_count() or 2) // 2)
        self.pool = concurrent.futures.ProcessPoolExecutor(max_workers=count) if count >= 2 else None

    def run(self, jobs):
        """findings_of each (path, bytes), in order: in the workers when there are many, else here."""
        if self.pool is not None and len(jobs) >= 32:
            try:
                return list(self.pool.map(findings_of, jobs, chunksize=2))
            except (OSError, concurrent.futures.process.BrokenProcessPool):
                self.close()
                self.pool = None
        return [findings_of(job) for job in jobs]

    def close(self):
        if self.pool is not None:
            self.pool.shutdown()


def scan_work(allowed):
    """(findings, scanned files) of what git would add: the work tree's files, and staged blobs that differ from both
    the work tree and HEAD."""
    index = tree_blobs(git("ls-files", "-z", "--stage"))
    has_head = subprocess.run(["git", "rev-parse", "--verify", "-q", "HEAD"], capture_output=True).returncode == 0
    head = tree_blobs(git("ls-tree", "-r", "-z", "HEAD")) if has_head else {}
    others = [os.fsdecode(p) for p in git("ls-files", "-z", "--others", "--exclude-standard").split(b"\0") if p]
    algo = git("rev-parse", "--show-object-format").strip().decode() or "sha1"
    found, jobs, staged = [], [], []
    for path in sorted(set(index) | set(others)):
        try:
            data = work_tree(path)
        except OverflowError:
            found.append((path, 0, f"larger than {MAX_SCAN} bytes, which the scan does not read"))
            continue
        except OSError as e:
            found.append((path, 0, f"cannot be read ({e.strerror})"))
            continue
        blob = index.get(path)
        if blob and blob != head.get(path):
            own = hashlib.new(algo, b"blob %d\0" % len(data) + data).hexdigest().encode() if data is not None else None
            if own != blob:
                staged.append((blob, path))
        if data is not None:
            jobs.append((path, data, ""))
    names = dict(staged)
    jobs += [(names[blob], data, " (staged)") for blob, data in read_objects([b for b, _ in staged])]
    workers = Workers()
    try:
        results = workers.run([(path, data) for path, data, _ in jobs])
    finally:
        workers.close()
    for (path, data, where), items in zip(jobs, results):
        file_hash = hashlib.sha256(data).hexdigest()
        found += [(path + where, line, what) for line, what, text in items if not allowed.match(path, text, file_hash)]
    return found, len(jobs)


def tree_entries(data, size):
    """(mode, name, id in hex) of each entry of a tree object whose ids have `size` bytes."""
    entries, at = [], 0
    while at < len(data):
        space = data.find(b" ", at)
        nul = data.find(b"\0", space + 1) if space >= 0 else -1
        if nul < 0 or nul + 1 + size > len(data):
            stop("git gave a tree the scan cannot read")
        entries.append((data[at:space], data[space + 1:nul], data[nul + 1:nul + 1 + size].hex().encode()))
        at = nul + 1 + size
    return entries


def count_batch(blobs, paths, allowed, workers, counts):
    """Adds the findings of some blobs to counts, {(path, what): [hits, versions, allowed hits]}: each blob is scanned
    once per kind of path it has (Rust, TypeScript or other), and each of those paths gets its kind's findings."""
    jobs, owners = [], []
    for blob, data in read_objects(blobs):
        kinds = {}
        for p in sorted(paths[blob]):
            kinds.setdefault((bool(SOURCE.search(p)), bool(RUST.search(p))), []).append(p)
        for (source, _), ps in kinds.items():
            jobs.append((ps[0] if source else "", data))
            owners.append((ps, hashlib.sha256(data).hexdigest()))
    for (ps, file_hash), items in zip(owners, workers.run(jobs)):
        for p in ps:
            per = {}
            for _, what, text in items:
                if what != NAMED:
                    per.setdefault(what, [0, 0])[1 if allowed.match(p, text, file_hash) else 0] += 1
            for what, (hits, ok) in per.items():
                c = counts.setdefault((p, what), [0, 0, 0])
                c[0], c[1], c[2] = c[0] + hits + ok, c[1] + 1, c[2] + ok


def scan_history(allowed):
    """{(path, what): [hits, versions, allowed hits]} over every blob the refs reach, named by each path it has in a
    commit, and the counts of blobs, paths and commits."""
    listed = {}
    for line in git("rev-list", "--objects", "--all").splitlines():
        object_id, space, path = line.partition(b" ")
        listed.setdefault(object_id, path if space else None)
    info = object_info(list(listed))
    trees = [o for o in listed if info[o][0] == b"tree"]
    entries = {o: tree_entries(data, len(o) // 2) for o, data in read_objects(trees)}
    # rev-list names each object once: every path comes from a walk down from the root trees instead.
    paths, seen, todo = {}, set(), [(b"", o) for o in trees if listed[o] == b""]
    while todo:
        prefix, tree = todo.pop()
        if (prefix, tree) in seen:
            continue
        seen.add((prefix, tree))
        for mode, entry, object_id in entries.get(tree, ()):
            if mode == b"40000":
                todo.append((prefix + entry + b"/", object_id))
            elif mode != b"160000":
                paths.setdefault(object_id, set()).add(os.fsdecode(prefix + entry))
    for object_id, path in listed.items():
        if info[object_id][0] == b"blob" and object_id not in paths:
            paths[object_id] = {os.fsdecode(path or object_id)}
    counts = {}
    every = sorted({p for ps in paths.values() for p in ps})
    for p in every:
        if NAMES.search(p):
            counts[(p, NAMED)] = [1, 1, 0]
    big = [b for b in paths if info[b][1] > MAX_SCAN]
    for blob in big:
        for p in paths[blob]:
            counts.setdefault((p, f"larger than {MAX_SCAN} bytes, which the scan does not read"), [1, 1, 0])
    wanted, workers = [b for b in paths if info[b][1] <= MAX_SCAN], Workers()
    try:
        for i in range(0, len(wanted), 1024):
            count_batch(wanted[i:i + 1024], paths, allowed, workers, counts)
    finally:
        workers.close()

    commits = sum(1 for o in listed if info[o][0] == b"commit")
    return counts, len(paths), len(every), commits


def ec_add(curve, a_point, b_point):
    """The sum of two points of a curve; None is the point at infinity."""
    p, a = CURVES[curve][0], CURVES[curve][1]
    if a_point is None or b_point is None:
        return b_point if a_point is None else a_point
    (x1, y1), (x2, y2) = a_point, b_point
    if x1 == x2 and (y1 + y2) % p == 0:
        return None
    if a_point == b_point:
        m = (3 * x1 * x1 + a) * pow(2 * y1, -1, p) % p
    else:
        m = (y2 - y1) * pow(x2 - x1, -1, p) % p
    x3 = (m * m - x1 - x2) % p
    return x3, (m * (x1 - x3) - y1) % p


def ec_mul(curve, k, point):
    total = None
    while k:
        if k & 1:
            total = ec_add(curve, total, point)
        point, k = ec_add(curve, point, point), k >> 1
    return total


def fresh_point(curve):
    """An uncompressed point of `curve`: its generator times a random number, made here."""
    p, _, _, gx, gy, n = CURVES[curve]
    size = (p.bit_length() + 7) // 8
    x, y = ec_mul(curve, 1 + int.from_bytes(os.urandom(size + 8), "big") % (n - 1), (gx, gy))
    return b"\x04" + x.to_bytes(size, "big") + y.to_bytes(size, "big")


def fresh_ed():
    """32 random bytes that encode an Ed25519 point of large order, made here."""
    while True:
        raw = os.urandom(32)
        if ed_point(raw) and not ed_weak(raw):
            return raw


def b58encode(raw):
    n, out = int.from_bytes(raw, "big"), ""
    while n:
        n, r = divmod(n, 58)
        out = B58[r] + out
    return "1" * (len(raw) - len(raw.lstrip(b"\0"))) + out


def self_test():
    """Makes each key form at run time and checks that the scan finds it, and that each look-alike passes; prints
    labels, never a value."""
    failures, counts = [], [0, 0, 0]

    def kinds(path, data):
        return sorted({what for _, what in file_findings(path, data)[0]})

    def expect(label, data, wanted, path="data.txt"):
        counts[0 if wanted else 1] += 1
        got = kinds(path, data if isinstance(data, bytes) else data.encode())
        if got != sorted(set(wanted)):
            failures.append(f"{label}: wanted {sorted(set(wanted)) or 'nothing'}, found {got or 'nothing'}")

    def check(label, ok):
        counts[2] += 1
        if not ok:
            failures.append(label)

    def string(raw):
        return len(raw).to_bytes(4, "big") + raw

    def der(tag, body):
        size = len(body).to_bytes((len(body).bit_length() + 7) // 8, "big")
        return bytes([tag]) + (bytes([len(body)]) if len(body) < 0x80 else bytes([0x80 | len(size)]) + size) + body

    def spki(algorithm, params, key):
        return der(0x30, der(0x30, der(0x06, oid(algorithm)) + params) + der(0x03, b"\0" + key))

    def lines(text):
        return b"\n".join(text[i:i + 64] for i in range(0, len(text), 64)) + b"\n"

    def url(raw):
        return base64.urlsafe_b64encode(raw).rstrip(b"=")

    def array(raw, form="%d"):
        return ", ".join(form % c for c in raw)

    def key_bytes(size):
        while True:
            raw = os.urandom(size)
            if not not_a_key(raw):
                return raw

    def no58(make):
        """An encoded value that is no base58 run as well, which one in seventy random ones of 32 bytes are."""
        while True:
            value = make()
            if not B58_RUN.fullmatch(value.decode()):
                return value

    def pair():
        """An Ed25519 seed and its public key."""
        seed = os.urandom(32)
        scalar = int.from_bytes(hashlib.sha512(seed).digest()[:32], "little") & ((1 << 254) - 8) | (1 << 254)
        x, y = ed_mul(scalar, ed_point(ED_BASE_Y.to_bytes(32, "little")))
        return seed + (y | (x & 1) << 255).to_bytes(32, "little")

    b64, ed, sk = base64.b64encode, b"ssh-" + b"ed25519", b"@openssh.com"
    public, secret = "base64 of a public key", "base64 of a certificate or private key"

    # The curves' constants: each generator lies on its curve and its order times it is the point at infinity.
    for curve, (p, a, b, gx, gy, n) in CURVES.items():
        check(f"{curve}'s generator is on its curve", (gy * gy - gx ** 3 - a * gx - b) % p == 0)
        check(f"{curve}'s order times its generator is the point at infinity", ec_mul(curve, n, (gx, gy)) is None)
    base = ed_point((ED_BASE_Y).to_bytes(32, "little"))
    check("Ed25519's order times its base point is the identity", base is not None and ed_mul(ED_L, base) == (0, 1))
    check("Ed25519's root of -1", ED_I * ED_I % ED_P == ED_P - 1)
    for dotted, body in (("1.2.840.10045.2.1", "2a8648ce3d0201"), ("2.16.840.1.101.3.4.3.17", "608648016503040311")):
        check(f"the OID {dotted} as DER encodes it", oid(dotted).hex() == body)

    # SSH keys and certificates of every type, each field's size as its format gives it; cut short or longer, they pass.
    rsa = [bytes([1, 0, 1]), b"\0" + os.urandom(256)]
    ecdsa = b"ecdsa-sha2-nistp"
    made_keys = [(ed, [fresh_ed()]), (b"ssh-" + b"ed448", [os.urandom(57)]), (b"ssh-" + b"rsa", rsa),
                 (b"rsa-sha2-" + b"256", rsa), (b"rsa-sha2-" + b"512", rsa), (b"ssh-mldsa44-" + b"ed25519", [os.urandom(1344)]),
                 (b"ssh-" + b"dss", [b"\0" + os.urandom(128), os.urandom(20), os.urandom(128), os.urandom(128)]),
                 (b"sk-" + ed + sk, [os.urandom(32), b"ssh:"]), (b"ssh-xmss" + sk, [b"XMSS_SHA2-256_W16_H10", os.urandom(64)])]
    made_keys += [(ecdsa + bits, [b"nistp" + bits, fresh_point("P-" + bits.decode())]) for bits in (b"256", b"384", b"521")]
    made_keys += [(head + ecdsa + b"256" + sk, [b"nistp256", fresh_point("P-256"), b"ssh:"]) for head in (b"sk-", b"webauthn-sk-")]
    made = []
    for kind, fields in made_keys:
        made.append((kind, string(kind) + b"".join(map(string, fields)), False))
        cert = kind + b"-cert" if b"mldsa" in kind else (kind[:-len(sk)] if kind.endswith(sk) else kind) + b"-cert-v01" + sk
        tail = os.urandom(12) + string(b"someone") + string(string(b"someone")) + os.urandom(16) + string(b"") * 3
        tail += string(string(ed) + string(fresh_ed())) + string(string(ed) + string(os.urandom(64)))
        made.append((cert, string(cert) + string(os.urandom(32)) + b"".join(map(string, fields)) + tail, True))
    check("the SSH types the scan knows are the ones this test makes",
          sorted(kind for kind, _, _ in made) == sorted(SSH_TYPES))
    for kind, blob, cert in made:
        label, text, what = kind.decode(), b64(blob), [SSH_CERT if cert else SSH_KEY]
        expect(f"{label} in a line", kind + b" " + text + b" someone@laptop\n", what)
        expect(f"{label} alone in a JSON string, unpadded", b'{"key": "' + text.rstrip(b"=") + b'"}\n', what)
        expect(f"{label} cut short", kind + b" " + text.rstrip(b"=")[:-4] + b"\n", [])
        expect(f"{label} with a byte more", b64(blob + b"\0") + b"\n", [])
    expect("an SSH signature", b64(string(ed) + string(os.urandom(64))) + b"\n", [])

    # SPKI and PKCS #8 of each key algorithm, in each encoding; cut short, of another algorithm or a head alone, they pass.
    rsa_key = der(0x30, der(0x02, b"\0" + os.urandom(256)) + der(0x02, bytes([1, 0, 1])))
    arc, ec = "2.16.840.1.101.3.4.", "1.2.840.10045.2.1"
    named = {"P-256": "1.2.840.10045.3.1.7", "P-384": "1.3.132.0.34", "P-521": "1.3.132.0.35", "secp256k1": "1.3.132.0.10"}
    infos = {curve: spki(ec, der(0x06, oid(o)), fresh_point(curve)) for curve, o in named.items()}
    infos.update({
        "RSA": spki("1.2.840.113549.1.1.1", der(0x05, b""), rsa_key),
        "DSA": spki("1.2.840.10040.4.1", der(0x30, der(0x02, os.urandom(128)) + der(0x02, os.urandom(20))),
                    der(0x02, os.urandom(128))),
        "X25519": spki("1.3.101.110", b"", os.urandom(32)),
        "X448": spki("1.3.101.111", b"", os.urandom(56)),
        "Ed25519": spki("1.3.101.112", b"", fresh_ed()),
        "Ed448": spki("1.3.101.113", b"", os.urandom(57)),
        "ML-DSA-65": spki(arc + "3.18", b"", os.urandom(1952)),
        "SLH-DSA-SHA2-128s": spki(arc + "3.20", b"", os.urandom(32)),
        "ML-KEM-768": spki(arc + "4.2", b"", os.urandom(1184)),
    })
    scalar = key_bytes(32)
    sec1 = der(0x30, der(0x02, b"\x01") + der(0x04, scalar) + der(0xA0, der(0x06, oid(named["secp256k1"]))))
    secrets = {
        "Ed25519 PKCS #8": der(0x30, der(0x02, b"\0") + der(0x30, der(0x06, oid("1.3.101.112")))
                               + der(0x04, der(0x04, key_bytes(32)))),
        "secp256k1 PKCS #8": der(0x30, der(0x02, b"\0") + der(0x30, der(0x06, oid(ec)) + der(0x06, oid(named["secp256k1"])))
                                 + der(0x04, sec1)),
        "ML-DSA-65 PKCS #8": der(0x30, der(0x02, b"\0") + der(0x30, der(0x06, oid(arc + "3.18"))) + der(0x04, der(0x80, key_bytes(32)))),
        "SEC1": sec1,
        "PKCS #1": der(0x30, der(0x02, b"\0") + b"".join(der(0x02, b"\x01" + os.urandom(n)) for n in (128, 2, 128, 64, 64, 64, 64, 64))),
    }
    for label, info in infos.items():
        expect(f"{label} SPKI in base64", b'public_key = "' + b64(info) + b'"\n', [public])
        expect(f"{label} SPKI in base64 lines", lines(b64(info)), [public])
        expect(f"{label} SPKI in hex", info.hex().encode(), ["hex of a public key"])
        expect(f"{label} SPKI in upper-case hex", info.hex().upper().encode(), ["hex of a public key"])
        coded = url(info)
        expect(f"{label} SPKI in base64url", b'"' + coded + b'"',
               ["base64url of a public key" if b"-" in coded or b"_" in coded else public])
        expect(f"{label} SPKI cut short", b64(info[:-1]) + b"\n", [])
    for label, info in secrets.items():
        expect(f"{label} in base64", b64(info) + b"\n", [secret])
        expect(f"{label} in hex", info.hex().encode(), ["hex of a certificate or private key"])
    expect("an RSA public key (PKCS #1) in base64", b64(rsa_key) + b"\n", [public])
    expect("an SPKI of another algorithm", b64(spki("1.2.3.4", b"", os.urandom(32))) + b"\n", [])
    expect("an SPKI whose key is test-keys' stand-in", spki("1.3.101.112", b"", b"dummy:t/" * 4).hex().encode(), [])
    expect("an EC SPKI whose point is off its curve", b64(infos["P-256"][:-1] + bytes([infos["P-256"][-1] ^ 1])), [])
    p256, text = infos["P-256"], b64(infos["RSA"])
    head, foot = b"-----BEGIN " + b"PUBLIC KEY-----\n", b"-----END " + b"PUBLIC KEY-----\n"
    for label, data, wanted in (
            ("a PEM public key", head + lines(b64(infos["Ed25519"])) + foot, [PEM_FOUND]),
            ("a PEM private key in a Rust string",
             b'const PEM: &str = "-----BEGIN ' + b"PRIVATE KEY-----\\n" + b"\\n".join(lines(b64(secrets["SEC1"])).split(b"\n"))
             + b'-----END PRIVATE KEY-----\\n";\n', [PEM_FOUND]),
            ("an SPKI as a 0x byte array", b"[" + b",\n ".join(b"0x%02x" % c for c in p256) + b"]",
             ["a byte array of a public key"]),
            ("an SPKI as decimals with a u8 suffix", b"vec![%du8, " % p256[0] + array(p256[1:]).encode() + b"]",
             ["a byte array of a public key"]),
            ("an SPKI as escaped bytes", b'b"' + b"".join(b"\\x%02x" % c for c in p256) + b'"', ["a byte array of a public key"]),
            ("an SPKI in split literals", b'KEY = "' + text[:100] + b'" +\n    "' + text[100:] + b'";\n', [public]),
            ("an SPKI over line continuations", b'"' + text[:100] + b'\\\n    ' + text[100:] + b'"\n', [public]),
            ("an SPKI with escaped line ends", b'"' + b"\\n".join(lines(text).split(b"\n")) + b'"', [public]),
            ("an SPKI in colon hex", b":".join(b"%02x" % c for c in p256), ["hex of a public key"]),
            ("an SPKI in base58", b58encode(p256).encode(), ["base58 of a public key"]),
            ("an SPKI inside other bytes, in hex", (os.urandom(9) + p256 + os.urandom(9)).hex().encode(),
             ["hex of a public key"]),
            ("an OpenSSH private key's bytes in base64", b64(OPENSSH_MAGIC + os.urandom(60)) + b"\n",
             ["an OpenSSH private key in base64", "base64 of an OpenSSH private key"]),
            ("a JSON Web Key", b'{"k' + b'ty": "OKP", "crv": "Ed25519", "x": "' + no58(lambda: url(fresh_ed())) + b'"}',
             [JWK_FOUND]),
            ("a JSON Web Key in TypeScript", b"const jwk = { k" + b'ty: "EC", crv: "P-256", x: "'
             + no58(lambda: url(os.urandom(32))) + b'", y: "' + no58(lambda: url(os.urandom(32))) + b'" };', [JWK_FOUND]),
            ("a test key seed", b"TEST_KEY_" + b"SEED=" + key_bytes(32).hex().encode() + b"\n",
             ["a test key seed", "hex named as a key"])):
        expect(label, data, wanted)
    for label, data in (
            ("the SPKI heads alone", b" ".join(info[:-len(key)].hex().encode() for info, key in (
                (infos["P-256"], infos["P-256"][-65:]), (infos["secp256k1"], infos["secp256k1"][-65:])))),
            ("a PEM format string", b'format!("-----BEGIN ' + b'{label}-----\\n{body}\\n-----END {label}-----\\n")'),
            ("an armor line alone", b"-----BEGIN " + b"PUBLIC KEY-----\n"),
            ("a JSON Web Key header made at run time", b'json!({"alg": "EdDSA", "jwk": {"k' + b'ty": "OKP", "crv": "Ed25519", '
             b'"x": URL_SAFE_NO_PAD.encode(raw)}})')):
        expect(label, data, [])

    # Armor with header lines and OpenPGP's checksum line, in each form a file has; signatures and messages pass.
    def armor(kind, headers, checksum=b""):
        return (b"-----BEGIN " + kind + b"-----\n" + headers + lines(b64(os.urandom(300))) + checksum
                + b"-----END " + kind + b"-----\n")

    checksum = b"=" + b64(os.urandom(3)) + b"\n"
    dek = b"Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC," + os.urandom(16).hex().upper().encode() + b"\n\n"
    for label, block in (
            ("an OpenPGP private key", armor(b"PGP PRIVATE KEY BLOCK", b"\n", checksum)),
            ("an OpenPGP public key with header lines",
             armor(b"PGP PUBLIC KEY BLOCK", b"Version: 1\nComment: a key: of someone\n\n", checksum)),
            ("an encrypted PEM key with header lines", armor(b"RSA PRIVATE KEY", dek))):
        expect(f"{label} in a file", block, [PEM_FOUND])
        expect(f"{label} with CRLF line ends", block.replace(b"\n", b"\r\n"), [PEM_FOUND])
        expect(f"{label} in a Rust string", b'const K: &str = "' + block.replace(b"\n", b"\\n") + b'";\n', [PEM_FOUND], "src/lib.rs")
        expect(f"{label} in split literals", b'K = ("' + b'\\n"\n     "'.join(block.split(b"\n")) + b'")\n', [PEM_FOUND], "k.py")
        expect(f"{label} in base64", b"key: " + b64(block) + b"\n", [f"base64 of {PEM_FOUND}"])
    for kind in (b"PGP SIGNATURE", b"PGP MESSAGE"):
        expect(f"an OpenPGP block of another kind, {kind.decode()}", armor(kind, b"\n", checksum), [])

    # A root seed's record in each encoding and its paper sheet; with checks that do not hold, they pass.
    record = b"SR" + b"01" + key_bytes(48) + key_bytes(32)
    record += hashlib.sha256(record).digest()[:4]

    def sheet(flip):
        rows = [(n, record[8 * n - 8:8 * n]) for n in range(1, 12)]
        return "".join(f"{n:02}  {row.hex(' ', 2)}  {hashlib.sha256(bytes([n]) + row).digest()[0] ^ flip:02x}\n" for n, row in rows)

    expect("a root seed record in hex", record.hex() + "\n", ["hex of a root seed record"])
    expect("a root seed record in base64", b64(record) + b"\n", ["base64 of a root seed record"])
    expect("a root seed record in a Rust const", f'const ROOT: &str = "{record.hex()}";\n', ["hex of a root seed record"], "src/lib.rs")
    expect("a root seed record whose checksum does not hold", (record[:-1] + bytes([record[-1] ^ 1])).hex() + "\n", [])
    expect("a root seed's sheet", "The sheet:\n\n" + sheet(0), ["a root seed's sheet"])
    expect("a root seed's sheet whose checks do not hold", sheet(1), [])

    # SEC1 keys inside other bytes, and Ed25519 pairs under no name.
    for curve, size in (("P-256", 32), ("P-384", 48), ("P-521", 66), ("secp256k1", 32)):
        for form, tail in (("alone", b""), ("with its curve", der(0xA0, der(0x06, oid(named[curve]))))):
            key = der(0x30, der(0x02, b"\x01") + der(0x04, key_bytes(size)) + tail)
            expect(f"a {curve} SEC1 key {form} inside other bytes", (os.urandom(9) + key + os.urandom(9)).hex(),
                   ["hex of a certificate or private key"])
    both = pair()
    for label, data, wanted in (
            ("as a JSON list", f"[{array(both)}]\n", ["a byte array of an Ed25519 key pair"]),
            ("in hex", both.hex() + "\n", ["hex of an Ed25519 key pair"]),
            ("in base64", b64(both) + b"\n", ["base64 of an Ed25519 key pair"]),
            ("whose halves do not match", (os.urandom(32) + both[32:]).hex() + "\n", [])):
        expect(f"an Ed25519 key pair {label}", data, wanted)

    # Points of each curve in each encoding, uncompressed, compressed and bare; off their curve or generators, they pass.
    for curve in CURVES:
        raw = fresh_point(curve)
        size = len(raw) // 2
        x, y = int.from_bytes(raw[1:1 + size], "big"), int.from_bytes(raw[1 + size:], "big")
        squeezed = bytes([2 + (y & 1)]) + raw[1:1 + size]
        gx, gy = CURVES[curve][3:5]
        same = [(q, qa, qb) for q, qa, qb, *_ in CURVES.values() if (q.bit_length() + 7) // 8 == size]
        both = [c for c, (q, qa, qb, *_) in CURVES.items() if (q.bit_length() + 7) // 8 == size and x < q
                and pow((x ** 3 + qa * x + qb) % q, (q - 1) // 2, q) == 1]
        far = x
        while any(far >= q or pow((far ** 3 + qa * far + qb) % q, (q - 1) // 2, q) != q - 1 for q, qa, qb in same) or any(
                B58_RUN.fullmatch(code(bytes([2]) + far.to_bytes(size, "big")).decode()) for code in (b64, url)):
            far = (far + 1) % (1 << (8 * size))
        for label, encode in (("base64", b64), ("base64url", url), ("hex", lambda r: r.hex().encode()),
                              ("upper-case hex", lambda r: r.hex().upper().encode())):
            for form, value in (("uncompressed", raw), ("compressed", squeezed), ("bare", raw[1:])):
                coded = encode(value)
                lead = "base64" if label == "base64url" and b"-" not in coded and b"_" not in coded else label.split()[-1]
                point = f"a {' or '.join(both if form == 'compressed' else [curve])} point (a public key)"
                expect(f"a {form} {curve} point in {label}", b'"value": "' + coded + b'"\n', [f"{lead} of {point}"])
            expect(f"a {curve} point off its curve in {label}", encode(raw[:-1] + bytes([raw[-1] ^ 1])) + b"\n", [])
            expect(f"a compressed x of no {curve} point in {label}",
                   encode(bytes([2]) + far.to_bytes(size, "big")) + b"\n", [])
            expect(f"{curve}'s generator in {label}",
                   encode(b"\x04" + gx.to_bytes(size, "big") + gy.to_bytes(size, "big")) + b"\n", [])

    # Base58 runs of a key's size, of a length that is no base64 of a key; runs of ones (zero bytes), of hex digits or
    # of another size pass.
    for size, length in ((32, 44), (64, 87)):
        run = ""
        while len(run) != length or encoded(run) or not (
                re.search(r"[1-9]", run) and re.search(r"[A-Z]", run) and re.search(r"[a-z]", run)):
            run = b58encode(key_bytes(size))
        what = [f"base58 of {size} bytes, a key{' pair' if size == 64 else ''}'s size"]
        for form, text in (("", f'"{run}"\n'), (" in an env file", f"PRIVATE_KEY={run}\n"),
                           (" as an option", f"agent --private-key={run} start\n")):
            expect(f"base58 of {size} bytes{form}", text, what)
        expect(f"base58 of {size} bytes in a Rust string of an env file",
               f'const ENV: &str = "PRIVATE_KEY={run}\\nPORT=1\\n";\n', what, "a.rs")
    expect("base58 of 32 zero bytes", '"' + "1" * 32 + '"\n', [])
    expect("base58 of 40 bytes", f'"{b58encode(os.urandom(40))}"\n', [])

    # Fixed bytes in Rust and TypeScript given to key constructors or named as keys.
    nums, hex32 = array(key_bytes(32)), key_bytes(32).hex()
    passed = "passed to a key constructor"
    for label, source, wanted in (
            ("a fill given to a key constructor", "fn k() -> SigningKey {\n    SigningKey::from_bytes(&[7u8; 32])\n}\n",
             [f"a fill {passed}"]),
            ("a byte array given to from_slice", f"fn k() {{\n    let k = p256::SecretKey::from_slice(&[{nums}]).unwrap();\n}}\n",
             [f"a byte array {passed}"]),
            ("a fill bound to a name, then given", "fn k() {\n    let seed = [9u8; 32];\n"
             "    let key = SigningKey::from_bytes(&seed);\n}\n", [f"a fill {passed}"]),
            ("a fill that a function returns, given", "fn base() -> [u8; 32] {\n    [5u8; 32]\n}\n\nfn k() -> SigningKey {\n"
             "    SigningKey::from_bytes(&base())\n}\n", [f"a fill {passed}"]),
            ("a const fill named as a seed", "const SEED: [u8; 32] = [3; 32];\n", ["a fill named as a key"]),
            ("hex named as a key", f'const SIGNING_KEY_HEX: &str = "{hex32}";\n', ["hex named as a key"]),
            ("a key named in a record's field", "fn r() -> PartyRecord {\n    PartyRecord {\n"
             "        ledger_service_key: hex::encode([1u8; 32]),\n        ..PartyRecord::default()\n    }\n}\n",
             ["a fill named as a key"]),
            ("a counting seed named as a seed", "fn s() {\n    let seed: [u8; 32] = core::array::from_fn(|i| i as u8 + 1);\n}\n",
             ["a counting seed named as a key"]),
            ("a counted range given", "fn k() {\n    let k = SigningKey::from_slice(&(1..=32u8).collect::<Vec<u8>>());\n}\n",
             [f"a counting seed {passed}"]),
            ("bytes counted up in a function a key constructor calls",
             "fn vector_seed(start: u8) -> [u8; 32] {\n    let mut out = [0u8; 32];\n"
             "    for (i, b) in out.iter_mut().enumerate() {\n        *b = start.wrapping_add(i as u8);\n    }\n    out\n}\n\n"
             "fn key() -> SigningKey {\n    SigningKey::from_bytes(&vector_seed(1))\n}\n", [f"a counting seed {passed}"]),
            ("a fill sealed with", "fn s(nonce: &[u8; 12], data: &[u8]) {\n    let sealed = seal(&[3u8; 32], nonce, data);\n}\n",
             [f"a fill {passed}"]),
            ("a seed for keygen_from_seed", "fn s() {\n    let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(&[4u8; 32]);\n}\n",
             [f"a fill {passed}"]),
            ("a fill of a const written as a key file",
             "fn w(dir: &Path) {\n    write_key(&dir, \"op-p384\", \"p384\", &[sample::OP_P384_SEED; 48]);\n}\n", [f"a fill {passed}"]),
            ("the first argument of sign_canonical", "fn s() {\n    let signed = message_signing::sign_canonical(&[6u8; 32], b\"\");\n}\n",
             [f"a fill {passed}"]),
            ("a fill bound under a name of other data, then given to a key type",
             "fn k() {\n    let digest: [u8; 32] = [9u8; 32];\n    let key = SigningKey::from_bytes(&digest);\n}\n", [f"a fill {passed}"]),
            ("a fill in a helper that also makes a run-time key",
             "fn seed() -> [u8; 32] {\n    let _ = test_keys::fresh::<32>();\n    [9u8; 32]\n}\n\nfn k() -> SigningKey {\n"
             "    SigningKey::from_bytes(&seed())\n}\n", [f"a fill {passed}"]),
            ("a hash of a label given", 'fn k() {\n    let seed: [u8; 32] = Sha256::digest(b"a label").into();\n'
             "    let key = SigningKey::from_bytes(&seed);\n}\n", [f"a hash of fixed text or a counter {passed}"]),
            ("a hash of a counter given", "fn k() {\n    for i in 0u32..9 {\n"
             "        let digest: [u8; 32] = Sha256::digest(i.to_le_bytes()).into();\n"
             "        let key = PartyPublicKey::from_bytes(&digest);\n    }\n}\n", [f"a hash of fixed text or a counter {passed}"]),
            ("a valid point given to PartyPublicKey", f"fn v() {{\n    let v = PartyPublicKey::Ed25519([{array(fresh_ed())}]);\n}}\n",
             [f"a byte array {passed}"]),
            ("a valid point in hex given to PartyPublicKey", f'fn v() {{\n    let v = PartyPublicKey::from_hex("{fresh_ed().hex()}");\n}}\n',
             [f"hex {passed}"]),
            ("a seed given to SealedPartyKey", "fn s() {\n    let k = SealedPartyKey::seal_ed25519(&mut [9u8; 32]).unwrap();\n}\n",
             [f"a fill {passed}"]),
            ("base64 named as a key", 'const SIGNING_KEY_B64: &str = "' + b64(key_bytes(32)).decode() + '";\n', ["base64 named as a key"]),
            ("base64url named as a key", 'const SECRET_KEY: &str = "' + no58(lambda: url(key_bytes(32))).decode() + '";\n',
             ["base64 named as a key"]),
            ("base64 decoded and given", 'fn k() {\n    let k = SigningKey::from_slice(&STANDARD.decode("' + b64(key_bytes(32)).decode()
             + '").unwrap());\n}\n', [f"base64 {passed}"]),
            ("hex in pieces named as a key",
             f'const PRIVATE_KEY: &str = concat!(\n    "{hex32[:20]}",\n    "{hex32[20:40]}",\n    "{hex32[40:]}",\n);\n', ["hex named as a key"]),
            ("a valid Ed25519 point given to VerifyingKey",
             f"fn v() {{\n    let v = VerifyingKey::from_bytes(&[{array(fresh_ed())}]);\n}}\n", [f"a byte array {passed}"])):
        expect(label, source, wanted, "src/lib.rs")
    for label, source, wanted in (
            ("a TypeScript fill given to getPublicKey", "const pub = ed.getPublicKey(new Uint8Array(32).fill(7));\n",
             [f"a fill {passed}"]),
            ("a TypeScript counting seed given to fromSeed",
             "const pair = nacl.sign.keyPair.fromSeed(Uint8Array.from({ length: 32 }, (_, i) => i));\n",
             [f"a counting seed {passed}"]),
            ("a TypeScript fill bound, then given", "const seed = new Uint8Array(32).fill(9);\nconst key = ed.getPublicKey(seed);\n",
             [f"a fill {passed}"])):
        expect(label, source, wanted, "web/key.ts")
    for label, data, wanted in (
            ("0x and 64 hex digits next to a key word", f"PRIVATE_KEY=0x{hex32}\n", ["0x and 64 hex digits named as a key"]),
            ("hex named as a key in JSON", f'{{"privateKey": "{hex32}"}}\n', ["hex named as a key"]),
            ("hex of 48 bytes named as a key", f"P384_SCALAR={key_bytes(48).hex()}\n", ["hex named as a key"]),
            ("hex named as a key in YAML", f"signer:\n  private_key: {hex32}  # P-256\n", ["hex named as a key"]),
            ("colon hex named as a key", f"private_key: {key_bytes(32).hex(':')}\n", ["hex named as a key"]),
            ("base64 of 32 bytes named as a key", b"PRIVATE_KEY=" + b64(key_bytes(32)) + b"\n", ["base64 named as a key"]),
            ("base64 of 64 bytes named as a key", b"export SECRET_KEY='" + b64(key_bytes(64)) + b"'\n", ["base64 named as a key"]),
            ("base64 named as a party's key", b"PARTY_AGENT_PRIVATE_KEY=" + b64(key_bytes(32)) + b"\n", ["base64 named as a key"]),
            ("base64 named as a key in JSON", b'{"privateKey": "' + b64(key_bytes(32)) + b'"}\n', ["base64 named as a key"]),
            ("base64 named as a key in YAML", b"private_key: " + b64(key_bytes(32)) + b"\n", ["base64 named as a key"]),
            ("numbers named as a key in JSON", f'{{"private_key": [{nums}]}}\n', ["a byte array named as a key"]),
            ("numbers over lines named as a key", '{"private_key": [\n  ' + nums.replace(", ", ",\n  ") + "\n]}\n",
             ["a byte array named as a key"]),
            ("a Python bytes literal named as a key", 'SIGNING_KEY = b"' + "".join(f"\\x{c:02x}" for c in key_bytes(32)) + '"\n',
             ["a byte array named as a key"])):
        expect(label, data, wanted, "config/agent.env")
    coded = no58(lambda: url(key_bytes(32))).decode()
    expect("base64url named as a key in JSON", f'{{"secretKey": "{coded}"}}\n',
           [f"base64{'url' if '-' in coded or '_' in coded else ''} named as a key"])
    expect("hex named as a party's key", f"PARTY_AGENT_PRIVATE_KEY={hex32}\n", ["hex named as a key"])

    # A raw key beside its name, in prose and in a source's strings; the same lines pass when the name is other data's.
    for label, line, path in (
            ("as an option", "agent --%s %s start\n", "a.sh"), ("in a Dockerfile", "ENV %s %s\n", "Dockerfile"),
            ("in a table", "| %s | `%s` |\n", "a.md"), ("in prose", "The %s: `%s`.\n", "a.md"),
            ("as an argument", 'fn f() {\n    command.env("%s", "%s");\n}\n', "a.rs"),
            ("in a Rust string of an env file", 'const E: &str = "PORT=1\\n%s=%s\\n";\n', "a.rs"),
            ("in a Rust string of JSON", 'const J: &str = "{\\"%s\\":\\"%s\\"}";\n', "a.rs")):
        for form, value in (("hex", hex32), ("base64", b64(key_bytes(32)).decode())):
            expect(f"{form} of a key {label}", line % ("private_key", value), [f"{form} named as a key"], path)
            expect(f"{form} of a hash {label}", line % ("tx_hash", value), [], path)
    for label, data in (
            ("base64 of a hash named as one", b"body_sha256: " + b64(os.urandom(32)) + b"\n"),
            ("a placeholder of base64's length", "PRIVATE_KEY=replace_this_with_the_private_key_of_your_ag\n"),
            ("hex after a key word in a sentence", f"the seed: {hex32} gives the hash above\n")):
        expect(label, data, [])

    # Look-alikes: fixed bytes that are no key, by their computation or their context.
    hashed = hashlib.sha256(os.urandom(32)).hexdigest()
    dummy = array(b"dummy:t/" * 4)
    p256_head = infos["P-256"][:-65].hex()
    pkcs8_head = secrets["secp256k1 PKCS #8"][:-len(sec1) + sec1.index(scalar)].hex()
    gx, gy = CURVES["P-256"][3:5]
    generator = array(b"\x04" + gx.to_bytes(32, "big") + gy.to_bytes(32, "big"), "0x%02x")
    for label, source in (
            ("ids and hashes", f'const PARTY: &str = "alice::1220{hashed}";\nconst CONTRACT: &str = "00{hashed}ca12{hashed}";\n'
             f'const TX_HASH: &str = "{hashed}";\nconst PACKAGE_ID: &str = "{hashed}";\n'),
            ("hash, id and signature types of fixed bytes", "fn t() {\n    let a = TxHash::for_tests([7u8; 32]);\n"
             "    let b = ControllerId([7u8; 32]);\n    let c = Hash32::from([1u8; 32]);\n"
             "    let d = Signature::from_bytes(&[5u8; 64]);\n}\n"),
            ("a node's seed in a record", "fn n() -> NodeSeed {\n    NodeSeed {\n        node_id: 0,\n"
             "        seed: vec![7u8; 32],\n    }\n}\n"),
            ("node seeds named as seeds, used only as such",
             f'const CREATE_SEED: &str = "{hashed}";\n\nfn tx() -> Tx {{\n    Tx {{\n        node_seeds: vec![\n'
             "            NodeSeed {\n                node_id: 0,\n                seed: hex::decode(CREATE_SEED).unwrap(),\n"
             "            },\n        ],\n    }\n}\n\nfn h() {\n    let seed: Hash = hex(CREATE_SEED).try_into().unwrap();\n}\n"),
            ("zero and ff fills", "fn k() {\n    let a = SigningKey::from_bytes(&[0u8; 32]);\n"
             "    let b = SigningKey::from_bytes(&[0xff; 32]);\n}\n"),
            ("test-keys' stand-in", f"fn k() {{\n    let a = SigningKey::from_bytes(&[{dummy}]);\n"
             '    let b = SigningKey::from_bytes(b"dummy:t/dummy:t/dummy:t/dummy:t/");\n'
             '    let c = VerifyingKey::from_bytes(&test_keys::dummy::<32>("v"));\n}\n'),
            ("a small-order and a non-canonical Ed25519 point given to VerifyingKey",
             f"fn v() {{\n    let a = VerifyingKey::from_bytes(&[{array(bytes([1]) + bytes(31))}]);\n"
             f"    let b = VerifyingKey::from_bytes(&[{array(ED_P.to_bytes(32, 'little'))}]);\n}}\n"),
            ("other data of a party", "fn p() {\n    let a = PartyId::from_bytes(&[9u8; 32]);\n    let b = PartyKeyId([9u8; 32]);\n}\n"),
            ("a hash of fixed text that is signed or compared", "fn h(key: &SigningKey) {\n"
             '    let hash: [u8; 32] = Sha256::digest(b"text").into();\n    let signature = key.sign(&hash);\n'
             '    assert_eq!(hash, sha256(b"text"));\n}\n'),
            ("a label given to test-keys", "fn k() -> SigningKey {\n"
             '    SigningKey::from_bytes(&test_keys::seed32("A_label_of_forty_three_characters_for_a_key"))\n}\n'),
            ("random bytes", "fn k() -> Result<SigningKey> {\n    let mut seed = [0u8; 32];\n"
             "    rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut seed)?;\n"
             "    Ok(SigningKey::from_bytes(&seed))\n}\n"),
            ("a credential id after a key constructor's key", "fn w(spki: &[u8]) {\n"
             "    let key = WebAuthnKey::new(spki, vec![7u8; 16], rp, origins, BackupPolicy::Any).unwrap();\n}\n"),
            ("messages that are signed", "fn s(sk: &SigningKey) {\n"
             '    let canonical = b"msg_type=RegisterAgent\\npublic_key=test\\n";\n    let sig = sign_canonical_p384(sk, canonical);\n'
             '    let message = *b"a message of thirty-two bytes!!!";\n'
             "    let s = Signer::try_sign_with_seed(sk, &[0u8; 32], &message, &[]);\n"
             '    let t = message_signing::sign_canonical(sk, b"the message, thirty-two bytes!!!");\n}\n'),
            ("a hash given to a signer", "fn s(signer: &Signer) {\n    let hash = [7u8; 32];\n"
             "    let signed = signer.sign_transaction(&TxHash::for_tests(hash));\n}\n"),
            ("DER heads of keys, given to key constructors", f'pub const P256_SPKI_PREFIX: &str = "{p256_head}";\n'
             f'pub const PKCS8_PREFIX_SECP256K1: &str = "{pkcs8_head}";\n'
             f'fn k() {{\n    let a = SecretKey::from_pkcs8_der(&hex::decode("{pkcs8_head}").unwrap());\n}}\n'),
            ("a curve's generator and orders given to key constructors",
             f"const G: [u8; 65] = [{generator}];\nfn k() {{\n    let a = VerifyingKey::from_sec1_bytes(&G);\n"
             f"    let b = SigningKey::from_bytes(&[{array(CURVES['P-256'][5].to_bytes(32, 'big'))}]);\n"
             f"    let c = SigningKey::from_bytes(&[{array(ED_L.to_bytes(32, 'little'))}]);\n}}\n"),
            ("a fake token with a junk signature", 'const TOKEN: &str = "eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJhbGljZSJ9.'
             + no58(lambda: url(os.urandom(64))).decode() + '";\n')):
        expect(label, source, [], "src/lib.rs")
    created = b"".join(b"\x0a" + bytes([len(s)]) + s for s in (
        b"alice::1220" + hashed.encode(), os.urandom(32), b"#pkg:Module:Template", hashed.encode()))
    for label, data in (
            ("a pin", f'sha256 = "{hashed}"\n'),
            ("a created event's blob", '{"createdEventBlob": "' + b64(created).decode() + '"}\n'),
            ("node seeds in JSON", f'{{"nodeSeeds": [{{"nodeId": 0, "seed": "{hashed}"}}]}}\n'),
            ("a fake token in JSON", '{"token": "eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJhbGljZSJ9.'
             + no58(lambda: url(os.urandom(64))).decode() + '"}\n'),
            ("a topology transaction around a stand-in key",
             (os.urandom(20) + spki("1.3.101.112", b"", b"dummy:t/" * 4) + os.urandom(20)).hex()),
            ("a SHA-256 fingerprint in colon hex", ":".join("%02X" % c for c in hashlib.sha256(b"x").digest()))):
        expect(label, data, [])
    with open(__file__, "rb") as f:
        expect("this scan's own source", f.read(), [], "scripts/ci/keys.py")

    # Long, damaged and deep inputs: a long constant takes no more time per byte, a warning quotes nothing, and a file
    # that cannot be scanned is a finding of its own.
    expect("a long hex constant", f'const BLOB: &str = "{os.urandom(40000).hex()}";\n', [], "src/lib.rs")
    with warnings.catch_warnings(record=True) as shown:
        warnings.simplefilter("always")
        expect("a bytes literal with an invalid escape", 'const A: &[u8] = b"\\x01\\d' + "a" * 40 + '";\n', [], "src/lib.rs")
    check("an invalid escape gives no warning", not shown)
    deep = b""
    while len(deep) < 4000:
        deep = der(0x30, deep)
    check("a deeply nested value is no key's head", not der_header(deep, 0, len(deep)))
    check("a file that cannot be scanned is a finding", findings_of(("a.rs", None)) == [(0, "cannot be scanned (AttributeError)", "")])
    with tempfile.NamedTemporaryFile("w", suffix=".toml") as broken:
        broken.write('[[allow]]\npath = "a.rs"\n')
        broken.flush()
        code = None
        try:
            with contextlib.redirect_stderr(io.StringIO()):
                load_allowed(broken.name)
        except SystemExit as e:
            code = e.code
    check("a damaged allow-list ends the run with exit code 2", code == 2)

    # Names: key files and folders, then look-alikes.
    for path, wanted in [(p, True) for p in (
            "authorized_keys", "home/someone/.ssh/authorized_keys2", "etc/ssh/authorized_principals", "allowed_signers",
            "known_hosts", "etc/ssh/ssh_known_hosts", "etc/ssh/ssh_host_ed25519_key", "etc/ssh/ssh_host_ecdsa_key.pub",
            "id_ecdsa-cert.pub", "id_ed25519", "id_rsa", "id_ed25519_sk-cert.pub", "user-cert.pub", ".ssh/config",
            "home/someone/.gnupg/trustdb.txt", "deploy/server.pem", "tls/agent.key", "atomic-quote-key.json",
            "ops/roots/root.sr01", "docs/release.pgp")] + [
            (p, False) for p in (
            "README.md", "crates/test-keys/src/lib.rs", "scripts/ci/keys.py", "src/authorized.rs", "known.txt",
            "id_rsa.txt", "src/keys/mod.rs", "docs/keys.md", "crates/agent-control/src/sig/p256.rs")]:
        check(f"the name {path} is {'refused' if wanted else 'let through'}", bool(NAMES.search(path)) == wanted)

    # The allow-list: a line by its hash and a file by its hash, at their path only; an entry no finding uses is unused.
    line, data = "let key = [7u8; 32];", b"the file's bytes"
    entries = [{"path": "a.rs", "line_sha256": sha256(line), "reason": "r"},
               {"path": "b.json", "file_sha256": hashlib.sha256(data).hexdigest(), "reason": "r"},
               {"path": "c.rs", "line_sha256": sha256("unused"), "reason": "r"}]
    allowed = Allowed(entries)
    check("an allowed line matches", allowed.match("a.rs", line, ""))
    check("another line does not match", not allowed.match("a.rs", line + " ", ""))
    check("the line at another path does not match", not allowed.match("d.rs", line, ""))
    check("an allowed file matches", allowed.match("b.json", "any line", hashlib.sha256(data).hexdigest()))
    check("an unused entry is reported", allowed.unused() == [entries[2]])

    # git's listings: a tree and the index, with links and submodules.
    blob, tree = b"1" * 40, b"2" * 40
    listing = (b"100644 blob " + blob + b"\tsrc/a.rs\x00120000 blob " + blob + b"\tlink\x00160000 commit " + tree
               + b"\tsub\x00040000 tree " + tree + b"\tdir\x00")
    check("ls-tree's blobs", tree_blobs(listing) == {"src/a.rs": blob, "link": blob})
    check("the index's blobs", tree_blobs(b"100644 " + blob + b" 0\tsrc/a.rs\x00160000 " + tree + b" 0\tsub\x00")
          == {"src/a.rs": blob})
    entry = b"100644 a.rs\x00" + bytes(range(20))
    check("a tree object's entries", tree_entries(entry, 20) == [(b"100644", b"a.rs", bytes(range(20)).hex().encode())])

    if failures:
        print("keys: the self-test failed:", file=sys.stderr)
        for failure in failures:
            print(f"  {failure}", file=sys.stderr)
        sys.exit(1)
    print(f"keys: self-test ok, {counts[0]} key forms found, {counts[1]} look-alikes passed, {counts[2]} other checks")


def plural(n, word):
    return f"{n} {word}{'' if n == 1 else 's'}"


def main():
    args = sys.argv[1:]
    if args == ["--self-test"]:
        self_test()
        return
    if len(set(args)) != len(args) or not set(args) <= {"--history", "--enforce"}:
        print(USAGE, file=sys.stderr)
        sys.exit(2)
    enforce = "--enforce" in args
    os.chdir(git("rev-parse", "--show-toplevel").rstrip(b"\n"))
    allowed = Allowed(load_allowed(ALLOWED))
    if "--history" in args:
        counts, blobs, paths, commits = scan_history(allowed)
        held = {k: v for k, v in counts.items() if v[0] > v[2]}
        if held:
            print("keys: history: blobs the refs reach hold keys, which stay in git until those commits are rewritten"
                  " (hits, then versions of the path):")
            for (path, what), (hits, versions, ok) in sorted(held.items()):
                print(f"  {path}: {what}: {hits - ok} in {versions} version{'s' if versions != 1 else ''}"
                      + (f" (and {ok} in allowed lines)" if ok else ""))
        total = sum(v[0] - v[2] for v in held.values())
        ok = sum(v[2] for v in counts.values())
        print(f"keys: history: {plural(blobs, 'blob')} at {plural(paths, 'path')} in {plural(commits, 'commit')}; "
              f"{plural(total, 'finding')} at {plural(len({p for p, _ in held}), 'path')}, {ok} more in allowed lines"
              + ("" if enforce else "; report only"))
        sys.exit(1 if enforce and held else 0)
    found, files = scan_work(allowed)
    unused = allowed.unused()
    if found:
        print("keys: these lines hold keys; make them at run time, keep them in ignored files, or allow them by"
              f" line hash with a reason in {ALLOWED}:")
        for path, line, what in sorted(found):
            print(f"  {path}:{line}: {what}" if line else f"  {path}: {what}")
    if unused:
        print(f"keys: {ALLOWED} entries that match no finding (remove them):")
        for entry in unused:
            digest = entry.get("line_sha256") or entry.get("file_sha256")
            print(f"  {entry['path']} ({'line' if 'line_sha256' in entry else 'file'} {digest[:12]}): {entry['reason']}")
    print(f"keys: {plural(files, 'file')}, {plural(len(found), 'finding')} at {plural(len({p for p, _, _ in found}), 'path')}, "
          f"{len(allowed.used)} of {len(allowed.entries)} allow-list entries used{'' if enforce else '; report only'}")
    sys.exit(1 if enforce and (found or unused) else 0)


if __name__ == "__main__":
    main()
