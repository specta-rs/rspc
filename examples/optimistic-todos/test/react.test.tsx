import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createRoot } from "react-dom/client";

import { TodoApp } from "../src/react";
import { describeTodoApp } from "./scenario";

describeTodoApp("React", QueryClient, (api, queryClient, container) => {
  const root = createRoot(container);
  root.render(
    <QueryClientProvider client={queryClient}>
      <TodoApp api={api} />
    </QueryClientProvider>,
  );
  return () => root.unmount();
});
