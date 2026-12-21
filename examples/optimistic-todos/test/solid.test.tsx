/** @jsxImportSource @solidjs/web */

import { render } from "@solidjs/web";
import { QueryClient, QueryClientProvider } from "@tanstack/solid-query";

import { TodoApp } from "../src/solid";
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
