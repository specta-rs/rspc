"use client";

import { createRspcContext } from "@rspc/tanstack-query/react";
import type { Procedures } from "../../../bindings";

export const { RspcProvider, useRspc, useRspcClient } =
	createRspcContext<Procedures>();
