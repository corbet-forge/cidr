import { Server } from "./server.js";
export default { fetch: (request, env) => new Server().fetch(request, env) };
