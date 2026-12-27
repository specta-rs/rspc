/** @jsxImportSource @solidjs/web */

import { optimisticReads } from "@rspc/tanstack-query/solid";
import { render } from "@solidjs/web";
import * as tanstack from "@tanstack/solid-query";
import { QueryClient, QueryClientProvider } from "@tanstack/solid-query";
import { createRenderEffect, Loading } from "solid-js";
import { expect, it } from "vitest";

import { createBackend } from "../src/backend";
import { TodoApp } from "../src/solid";
import { createTodo } from "../src/writes";
import { describeTodoApp } from "./scenario";

describeTodoApp("Solid", QueryClient, (api, queryClient, container) =>
  render(
    () => (
      <QueryClientProvider client={queryClient}>
        <TodoApp api={api} />
      </QueryClientProvider>
    ),
    container,
  ),
);

const useQueries = optimisticReads(tanstack.useQueries);
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

it("shows writes through useQueries of Solid Query, with and without combine, during a refetch", async () => {
  const { api } = createBackend({ latency: { list: 30, count: 5, create: 15 } });
  const queryClient = new QueryClient({
    defaultOptions: { queries: { staleTime: Infinity, retry: false } },
  });
  const frames: Record<"each" | "combined", string[]> = { each: [], combined: [] };
  let create!: (title: string) => void;
  function Totals() {
    const queries = () => [api.todos.list.queryOptions(), api.todos.count.queryOptions()] as const;
    const each = useQueries(() => ({ queries: queries() }));
    const combined = useQueries(() => ({
      queries: queries(),
      combine: ([list, count]) => ({ text: `${list.data.length}/${count.data}` }),
    }));
    const mutation = tanstack.useMutation(() => createTodo(api));
    create = (title) => void mutation.mutate({ title });
    const watch = (name: keyof typeof frames, read: () => string) =>
      createRenderEffect(read, (frame) => {
        if (frames[name].at(-1) !== frame) frames[name].push(frame);
      });
    watch("each", () => `${each[0].data.length}/${each[1].data}`);
    watch("combined", () => combined.text);
    return null;
  }
  const container = document.body.appendChild(document.createElement("div"));
  const dispose = render(
    () => (
      <QueryClientProvider client={queryClient}>
        <Loading fallback={null}>
          <Totals />
        </Loading>
      </QueryClientProvider>
    ),
    container,
  );
  await wait(60);
  expect(frames).toEqual({ each: ["2/2"], combined: ["2/2"] });
  void queryClient.invalidateQueries(api.todos.pathFilter());
  create("c");
  await wait(2);
  expect(queryClient.isFetching()).toBeGreaterThan(0);
  expect([frames.each.at(-1), frames.combined.at(-1)]).toEqual(["3/3", "3/3"]);
  await wait(150);
  expect(queryClient.isMutating()).toBe(0);
  expect(frames).toEqual({ each: ["2/2", "3/3"], combined: ["2/2", "3/3"] });
  dispose();
  queryClient.clear();
});
