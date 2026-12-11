# Contributing to SHAI
 
This project accepts contributions. In order to contribute, you should
pay attention to a few things:
 
1. your code must follow the coding style rules
2. your code must be unit-tested
3. your code must be documented
4. your work must be signed (see below)
5. you may contribute through GitHub Pull Requests
 
# Running Tests

Tests that call a real LLM provider are skipped unless you opt in with
`SHAI_LIVE_LLM_TESTS=1`, for example:

    SHAI_LIVE_LLM_TESTS=1 cargo test -p shai-core -- runners::
    SHAI_LIVE_LLM_TESTS=1 cargo test -p shai-core -- tools::tests_llm
    SHAI_LIVE_LLM_TESTS=1 cargo test -p shai-llm

The coder, searcher and tool tests use your `shai auth` config file and fail
if there is none, rather than falling back to shai's built-in default
OVHcloud endpoint. The gerund tests read provider environment variables
directly (e.g. `OPENROUTER_API_KEY`), falling back to a local Ollama. The
`shai-llm` provider tests read provider environment variables (e.g.
`OPENAI_API_KEY`) and skip any provider whose key is unset. All of them may
cost tokens.

The gate only covers LLM calls. Other tests may still touch the network: for
example, the MCP tests in `shai-core/src/tools/mcp` launch `uvx mcp-server-fetch`
and fetch a URL when `uvx` is installed.

New tests should mock HTTP with `mockito`; a test that needs a live model must
return early via `skip_unless_live_llm`.

# Release Process

When creating a new release, make sure to update the version in the following locations:

1. **Main CLI version**: Update `version` in `shai-cli/Cargo.toml`
2. **Core crate version**: Update `version` in `shai-core/Cargo.toml` 
3. **LLM crate version**: Update `version` in `shai-llm/Cargo.toml`
4. **Macros crate version**: Update `version` in `shai-macros/Cargo.toml`

The version banner in the CLI logo is automatically generated from the main CLI crate version using `env!("CARGO_PKG_VERSION")`, so no manual update is needed for the display version.

After updating versions:
1. Run `cargo check` to ensure everything compiles
2. Create a git tag with the new version number
3. Push the tag to trigger the release workflow

# Submitting Modifications
 
The contributions should be submitted through Github Pull Requests
and follow the DCO which is defined below.
 
# Licensing for new files
 
SHAI is licensed under a APACHE 2.0 license. Anything
contributed to SHAI must be released under this license.
 
When introducing a new file into the project, please make sure it has a
copyright header making clear under which license it's being released.
 
# Developer Certificate of Origin (DCO)
 
To improve tracking of contributions to this project we will use a
process modeled on the modified DCO 1.1 and use a "sign-off" procedure
on patches that are being emailed around or contributed in any other
way.
 
The sign-off is a simple line at the end of the explanation for the
patch, which certifies that you wrote it or otherwise have the right
to pass it on as an open-source patch.  The rules are pretty simple:
if you can certify the below:
 
By making a contribution to this project, I certify that:
 
(a) The contribution was created in whole or in part by me and I have
    the right to submit it under the open source license indicated in
    the file; or
 
(b) The contribution is based upon previous work that, to the best of
    my knowledge, is covered under an appropriate open source License
    and I have the right under that license to submit that work with
    modifications, whether created in whole or in part by me, under
    the same open source license (unless I am permitted to submit
    under a different license), as indicated in the file; or
 
(c) The contribution was provided directly to me by some other person
    who certified (a), (b) or (c) and I have not modified it.
 
(d) The contribution is made free of any other party's intellectual
    property claims or rights.
 
(e) I understand and agree that this project and the contribution are
    public and that a record of the contribution (including all
    personal information I submit with it, including my sign-off) is
    maintained indefinitely and may be redistributed consistent with
    this project or the open source license(s) involved.
 
 
then you just add a line saying
 
    Signed-off-by: Random J Developer <random@example.org>
 
using your real name (sorry, no pseudonyms or anonymous contributions.)