import { PrefetchedView } from "../rsc-prefetch/prefetched-view";
import { Increment } from "./increment";
export default function MutationPage() {
  return (
    <main>
      <h1>Mutation</h1>
      <PrefetchedView />
      <Increment />
    </main>
  );
}
