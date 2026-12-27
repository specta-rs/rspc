import { useMutation, useSuspenseQuery } from "@tanstack/react-query";
import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/")({
  // Runs on the server for the first page and in the browser for later navigations.
  loader: ({ context: { queryClient, rspc } }) =>
    queryClient.ensureQueryData(rspc.counter.queryOptions()),
  errorComponent: () => <p>Set the cookie demo=blue or demo=green to pick an account.</p>,
  component: Counter,
});

function Counter() {
  const { rspc, queryClient } = Route.useRouteContext();
  const { data: counter } = useSuspenseQuery(rspc.counter.queryOptions());
  const increment = useMutation(
    rspc.increment.mutationOptions({
      // The number moves with the click, and any number of quick clicks count once each.
      optimistic: (_, update) =>
        update(rspc.counter, ([account, value]): [string, number] => [account, value + 1]),
      onSuccess: () => queryClient.invalidateQueries(rspc.counter.pathFilter()),
    }),
  );
  return (
    <main>
      <p>{`${counter[0]} counter = ${counter[1]}`}</p>
      <button type="button" onClick={() => increment.mutate()}>
        Add one
      </button>
    </main>
  );
}
