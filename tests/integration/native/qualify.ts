import { readFileSync } from "node:fs";
import { Session, type Agent, type Launch, type Policy } from "@cadre-dev/sdk";

const { policy, launch, agent }: { policy: Policy; launch: Launch; agent: Agent } = JSON.parse(readFileSync(0, "utf8"));
await using session = await Session.open({ runtime: process.env.CADRE_RUNTIME, policy });
const result = await session.agent(launch, agent);
console.log(JSON.stringify({ output: result.output, report: result.report.agent }));
