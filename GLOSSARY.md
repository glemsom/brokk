# Glossary

## Trust rail

The right-hand panel that shows the sandbox posture, live telemetry,
session/VCS provenance, loaded project instructions, and invoked skills. It is
an inspector for the active agent tab: telemetry (model, context window, turns,
tokens, cache, elapsed), session GUID/temp, and invoked skills come from the
active tab, while posture, workspace/branch, writable paths, and instructions
are session-wide. Its layout is decided from the rail rectangle and the current
`TrustInfo`.

## Rail plan

The trust rail's layout for one frame: the reserved face area, the sections
that fit in reading order, and each section's accent and rectangle. It is
computed once and consumed by both the text renderer and the pixel-chrome
planner.

## Pixel chrome

The optional pixel-drawn card surfaces, rims, pills, shadows, and glows placed
behind the text cells on terminals that support Kitty graphics. Text layout and
interaction stay in ordinary cells.

## Transcript block

One entry in an agent tab's transcript; owns its kind and body, image
attachments, tool call card, and expansion state.

## MCP server

A configured Model Context Protocol process (currently stdio) reached only
through the host-side bridge and the `brokk mcp` CLI. User-configured servers
are the trusted side of the MCP trust boundary; their tools are invoked with
JSON arguments and normalized JSON results.
