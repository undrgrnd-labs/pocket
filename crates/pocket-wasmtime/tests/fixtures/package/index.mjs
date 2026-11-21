import { z } from "zod";

export const kind = typeof z.toJSONSchema;

export const schema = z.toJSONSchema(z.object({ name: z.string() }));
