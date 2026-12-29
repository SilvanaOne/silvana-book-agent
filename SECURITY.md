# How to report a weakness

Please do not open a public issue or pull request for a weakness. Report it privately on GitHub:

1. Open <https://github.com/SilvanaOne/silvana-book-agent/security/advisories/new>.
2. Write which version (`cloud-agent --version`, or the commit), what happens, and the smallest example that shows it.
3. Do not put a real key, token or password into the report. Made-up values are enough.

**What we want to know most:** a transaction that the agent signs although its checks should refuse it; a way to get a key, a token or a
private value out of the agent, its logs or its store; input from the network that stops the agent; a release file that does not match
`checksums.txt`.

**Supported version:** the newest release only.
