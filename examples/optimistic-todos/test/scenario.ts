import type { QueryClient, QueryClientConfig } from "@tanstack/query-core";
import { describe, expect, it } from "vitest";

import { type Api, type BackendOptions, createBackend } from "../src/backend";

/** One state of the page: every row as the user reads it, and the count line. */
interface Frame {
  rows: string[];
  total: string;
}

/**
 * Two backends that differ in which read is slow. A mutation settles after its slowest read, so
 * in each one a different query has the new data long before its mutation is done.
 */
const BACKENDS: Record<string, BackendOptions["latency"]> = {
  "the list lands first": { list: 5, count: 40, create: 15, toggle: 15, remove: 15 },
  "the count lands first": { list: 40, count: 5, create: 15, toggle: 15, remove: 15 },
};

async function until(check: () => boolean, what: string) {
  const deadline = Date.now() + 3_000;
  while (!check()) {
    if (Date.now() > deadline) throw new Error(`timed out waiting until ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 2));
  }
}

/**
 * Run the scenario against each backend. Each framework brings its own `QueryClient` class and
 * `mount`, which renders the app into `container` and returns how to take it down again.
 */
export function describeTodoApp<C extends QueryClient>(
  framework: string,
  Client: new (config: QueryClientConfig) => C,
  mount: (api: Api, queryClient: C, container: HTMLElement) => () => void,
) {
  describe(`${framework} todo app`, () => {
    for (const [name, latency] of Object.entries(BACKENDS)) {
      it(`never shows a duplicate or a flash when ${name}`, async () => {
        const backend = createBackend({ latency });
        const queryClient = new Client({
          defaultOptions: { queries: { staleTime: Infinity, retry: false } },
        });
        const container = document.body.appendChild(document.createElement("div"));
        const unmount = mount(backend.api, queryClient, container);
        try {
          await useTheApp(container, backend, queryClient);
        } finally {
          unmount();
          container.remove();
          queryClient.clear();
        }
      });
    }
  });
}

/**
 * Use the mounted app the way a person would and record every state the page goes through.
 * The checks are about all of those states, not only the last one.
 */
async function useTheApp(
  container: HTMLElement,
  backend: ReturnType<typeof createBackend>,
  queryClient: QueryClient,
) {
  const read = (): Frame => ({
    rows: [...container.querySelectorAll("li")].map((li) => {
      const title = li.querySelector("span")!.textContent;
      return `${li.classList.contains("done") ? "[x]" : "[ ]"} ${title}`;
    }),
    total: container.querySelector('[data-testid="total"]')?.textContent ?? "",
  });
  const frames: Frame[] = [];
  const record = () => {
    const frame = read();
    if (JSON.stringify(frames.at(-1)) !== JSON.stringify(frame)) frames.push(frame);
  };
  const observer = new MutationObserver(record);

  const row = (title: string) =>
    [...container.querySelectorAll("li")].find(
      (li) => li.querySelector("span")!.textContent === title,
    );
  const shows = (title: string) => row(title) !== undefined;
  const add = (title: string) => {
    container.querySelector<HTMLInputElement>('input[name="title"]')!.value = title;
    container
      .querySelector("form")!
      .dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
  };
  /** Delete a row, once it has the id that the server gave it. */
  const remove = async (title: string) => {
    const button = () => row(title)?.querySelector("button");
    await until(() => button()?.disabled === false, `${title} is saved`);
    button()!.click();
    await until(() => !shows(title), `${title} is gone`);
  };
  const idle = () => queryClient.isMutating() === 0 && queryClient.isFetching() === 0;

  await until(() => read().rows.length === 2 && read().total === "2 todos", "the app has loaded");
  record();
  observer.observe(container, {
    subtree: true,
    childList: true,
    characterData: true,
    attributes: true,
  });

  // Each action shows at once, long before the server answers.
  add("Write tests");
  await until(() => shows("Write tests"), "the new row is shown");
  row("Buy milk")!.querySelector<HTMLInputElement>('input[type="checkbox"]')!.click();
  await until(() => row("Buy milk")!.classList.contains("done"), "the row is checked");
  await remove("Walk dog");
  expect(queryClient.isMutating()).toBeGreaterThan(0);
  await until(idle, "every write has settled");

  // A refetch is under way when the user acts, as with polling or a focused window.
  void queryClient.invalidateQueries(backend.api.todos.pathFilter());
  expect(queryClient.isFetching()).toBeGreaterThan(0);
  const kept = row("Buy milk");
  add("Mid-refetch");
  await until(() => shows("Mid-refetch"), "the row added during a refetch is shown");
  expect(queryClient.isFetching()).toBeGreaterThan(0);
  // Rows that did not change keep their elements, and with them focus and scroll position.
  expect(row("Buy milk")).toBe(kept);
  await until(idle, "the refetch and the write have settled");
  await remove("Mid-refetch");
  await until(idle, "the removal has settled");

  // Two writes overlap. Neither waits for the other, and neither shows twice.
  add("One");
  add("Two");
  await until(() => shows("One") && shows("Two"), "both rows are shown");
  expect(queryClient.isMutating()).toBe(2);
  await until(idle, "both writes have settled");
  await remove("One");
  await remove("Two");
  await until(idle, "both removals have settled");

  // The server rejects this one: the row is shown, then taken back.
  add("Shout!");
  await until(() => shows("Shout!"), "the rejected row is shown");
  await until(() => idle() && !shows("Shout!"), "the rejected row is rolled back");
  await until(() => container.querySelector('[role="alert"]') !== null, "the error is shown");
  observer.disconnect();
  record();

  const titles = frames.map((frame) => frame.rows.map((text) => text.slice(4)));
  const firstWith = (check: (index: number) => boolean) => frames.findIndex((_, i) => check(i));

  // No duplicates: a row never appears twice, as its optimistic and its real self.
  for (const shown of titles) expect(new Set(shown).size).toBe(shown.length);

  // No flashes: once shown a write stays shown, through its own settlement and the others'.
  const added = firstWith((i) => titles[i].includes("Write tests"));
  const checked = firstWith((i) => frames[i].rows.includes("[x] Buy milk"));
  const removed = firstWith((i) => i > checked && !titles[i].includes("Walk dog"));
  expect(Math.min(added, checked, removed)).toBeGreaterThan(0);
  expect(titles.slice(added).every((shown) => shown.includes("Write tests"))).toBe(true);
  expect(frames.slice(checked).every((frame) => frame.rows.includes("[x] Buy milk"))).toBe(true);
  expect(titles.slice(removed).some((shown) => shown.includes("Walk dog"))).toBe(false);

  // The count is never applied twice (5, or 1), though its reducers only add and subtract one.
  expect([...new Set(frames.map((frame) => frame.total))].toSorted()).toEqual([
    "2 todos",
    "3 todos",
    "4 todos",
  ]);
  // Neither does a write leave and come back.
  for (const title of ["Mid-refetch", "One", "Two", "Shout!"]) {
    const changes = titles.filter(
      (t, i) => i > 0 && t.includes(title) !== titles[i - 1].includes(title),
    );
    expect(changes, title).toHaveLength(2);
  }

  // The page ends on what the server has.
  expect(frames.at(-1)).toEqual({ rows: ["[x] Buy milk", "[ ] Write tests"], total: "2 todos" });
  expect(backend.todos().map((todo) => todo.title)).toEqual(["Buy milk", "Write tests"]);
  expect(container.querySelector('[role="alert"]')!.textContent).toBe("No shouting");
  // Each write was on screen before the server answered it.
  expect(frames.length).toBeGreaterThan(5);
}
