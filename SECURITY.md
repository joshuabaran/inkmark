# Security policy

## Supported versions

Security fixes apply to the latest release and the `master` branch.

## Reporting a vulnerability

Report security vulnerabilities privately through [GitHub security advisories](https://github.com/joshuabaran/inkmark/security/advisories/new). Do not open a public issue, pull request, or discussion for an undisclosed vulnerability.

Include the following details in your report:

- The affected inkmark version or git commit SHA.
- Exact steps to reproduce the vulnerability.
- A minimal input file, such as a Markdown note or image, if an input triggers the issue.
- The impact you expect if the vulnerability is exploited.

## Scope

inkmark is a local Linux desktop editor that makes no network requests. Security-relevant boundaries include the following areas:

- Parsing untrusted Markdown, plain text, YAML frontmatter, raster images, and SVG or SVGZ files.
- Opening links and local files with `Ctrl+click`, including scheme filtering and executable-file checks.
- Writing and restoring crash-recovery files under `$XDG_STATE_HOME/inkmark/recovery/`.
- Generating standalone HTML and PDF exports, including local image embedding and math rendering.
