import { createClient, httpTransport } from "@rspc/client";
import { expect, expectTypeOf, it } from "vitest";

import { setupRustServer } from "../../packages/client/test/rust-server";
import type { Post, PostWithAuthor, Procedures } from "./bindings";

const server = setupRustServer({ packageName: "example-dependent-reads" });

it("loads the same visible authors in one request per screen", async () => {
  const requests: string[] = [];
  const client = createClient<Procedures>({
    transport: httpTransport({
      url: server.url,
      fetch: (target, init) => {
        requests.push(new URL(String(target)).pathname);
        return fetch(target, init);
      },
    }),
  });

  const rows = await client.postsWithAuthors.query(25);
  const feed = await client.feed.query({ limit: 25, includeAuthors: true });
  expect(requests).toEqual(["/rspc/postsWithAuthors", "/rspc/feed"]);
  expectTypeOf(rows).toEqualTypeOf<PostWithAuthor[]>();
  expectTypeOf(rows).not.toMatchTypeOf<Post[]>();
  expect(rows).toHaveLength(25);
  expect(feed.authors?.map((author) => author.id)).toEqual([1, 2, 4, 5, 6]);
  expect(rows).toEqual(
    feed.posts.map((post) => ({
      post,
      author: feed.authors?.find((a) => a.id === post.authorId) ?? null,
    })),
  );

  const bare = await client.posts.query(25);
  expect(bare).toEqual(feed.posts);
  expect(await client.authors.query([2, 3, 1, 2])).toEqual([
    { id: 2, name: "Author 2" },
    { id: 1, name: "Author 1" },
    { id: 2, name: "Author 2" },
  ]);
  await expect(client.authors.query(bare.map((p) => p.authorId))).rejects.toMatchObject({
    kind: "domain",
    error: "TooManyAuthors",
  });
  await expect(client.postsWithAuthors.query(26)).rejects.toMatchObject({
    kind: "domain",
    error: "PageTooLarge",
  });
});
