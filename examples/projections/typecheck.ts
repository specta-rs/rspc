import type { Procedures, ProjectDetail } from "./bindings";

declare const summary: Procedures["summary"]["output"];
declare const summaries: Procedures["summaries"]["output"];
declare const detail: Procedures["detail"]["output"];
declare const details: Procedures["details"]["output"];

summary.projectName satisfies string;
summaries.map((project) => project.id) satisfies number[];
detail satisfies ProjectDetail;
details.map((project) => project.notes) satisfies string[];

// @ts-expect-error Only the wire name is public.
summary.name satisfies unknown;
// @ts-expect-error A summary never carries notes.
summaries.map((project) => project.notes);
// @ts-expect-error Even a detail omits the private lookup key.
detail.notes_key satisfies unknown;
// @ts-expect-error Team membership stays on the server.
details.map((project) => project.team_id);
