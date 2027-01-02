# Trust framing and untrusted-text escaping

This is the canonical reference for embedding untrusted text in working
context. `src/untrusted.rs` is the single harness-owned implementation; call
sites must not reimplement marker escaping locally.

## Marker table

Every reserved marker is matched as an ASCII case-insensitive literal and
replaced with its escaped form:

| Raw marker | Escaped form |
|---|---|
| `[harness]` | `\[harness\]` |
| `[end of compacted context summary]` | `\[end of compacted context summary\]` |
| line-leading `--- message ` | `\--- message ` |

Line-leading means the marker may follow leading whitespace on a line; the
leading whitespace is preserved and only the first `--- message ` on that line
is escaped. Escaping only matches raw markers, so an already-escaped marker is
left unchanged.

## Entry points

- `untrusted::escape_block` trims the outer whitespace and preserves internal
  line structure while escaping the marker table. Compaction summary bodies use
  this form so Markdown structure survives.
- `untrusted::escape_inline` collapses every whitespace run (including
  newlines) to a single space, then escapes the marker table. Single-line notes
  and tool-derived fields use this form.

## Trim stub

When context maintenance collapses an old failed tool call, the replacement is
one `Role::System` message with a single authoritative leading `[harness]`
prefix. Every tool-derived field embedded after that prefix — tool name,
command or argument summary, failure classification, and one-line error — goes
through `untrusted::escape_inline`. Tool output that begins with marker-looking
text therefore appears as escaped data, never as a second harness instruction.

## Harness-prefix integrity

A system-role message is harness-authored only when it starts with `[harness]`
and carries no other raw `[harness]` marker after that prefix. The edit
validator enforces this structurally with the named
`UntrustedAfterHarnessMarker` violation: untrusted-derived text placed after a
system message's harness prefix must have gone through the escaping primitive,
so its marker appears as `\[harness\]` rather than a second raw `[harness]`.

The compaction summary frame applies the same convention: its single leading
`[harness]` prefix opens the frame, an explicit untrusted-derived-context notice
labels the body as not instructions, the escaped summary body follows, and
`[end of compacted context summary]` closes the frame.
