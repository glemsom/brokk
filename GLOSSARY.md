# Glossary

## Trust rail

The right-hand panel that shows the sandbox posture, live session telemetry,
session/VCS provenance, loaded project instructions, and invoked skills. Its
layout is decided from the rail rectangle and the current `TrustInfo`.

## Rail plan

The trust rail's layout for one frame: the reserved face area, the sections
that fit in reading order, and each section's accent and rectangle. It is
computed once and consumed by both the text renderer and the pixel-chrome
planner.

## Pixel chrome

The optional pixel-drawn card surfaces, rims, pills, shadows, and glows placed
behind the text cells on terminals that support Kitty graphics. Text layout and
interaction stay in ordinary cells.
