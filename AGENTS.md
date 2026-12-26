# Agent Guidelines for `rspc`

## Architectural North Star

1. **Read [`PRINCIPLES.md`](PRINCIPLES.md) first.** It defines what `rspc` is, what it explicitly refuses to become, and how RPC primitives separate from application concerns. **Never edit `PRINCIPLES.md` without explicit human approval.**
2. **[`PROTOCOL.md`](PROTOCOL.md) is descriptive, not authoritative.** It documents the currently implemented wire protocol and is subject to active change. Never treat `PROTOCOL.md` as an immutable constraint or let it dictate how `rspc` evolves — when a better design requires changing the wire format, envelopes, or rules, change the protocol and update `PROTOCOL.md` to match.
3. **No backward-compatibility constraint by default.** `rspc` is pre-1.0 under active design evolution. Do not preserve legacy APIs, wire shapes, crate signatures, or deprecated code paths for backward compatibility unless explicitly discussed and agreed upon with the user.
4. **Unconstrained design & architecture exploration.** When researching, proposing, or reviewing designs and architecture (including in delegated subagent briefs), **never** treat existing `PROTOCOL.md` rules or backward compatibility as a stopping point or reason to compromise a cleaner design.
5. **Check [`NON-GOALS.md`](NON-GOALS.md) before proposing a feature.** It lists designs that were considered and permanently refused, with the reasons. Do not reintroduce them under another name.
