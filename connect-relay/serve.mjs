import { readFileSync } from "node:fs";
import { createPrivateKey } from "node:crypto";
import pg from "pg";
import { fabricRelay, postgresAuthority } from "./fabric.mjs";

const config = JSON.parse(readFileSync(process.argv[2], "utf8"));
const database = new pg.Pool({max:4, connectionTimeoutMillis:4000, statement_timeout:4000});
const service = fabricRelay({
  credentials:{key:readFileSync(config.key), cert:readFileSync(config.cert), ca:readFileSync(config.ca)},
  admissionKey:createPrivateKey(readFileSync(config.admissionKey)),
  hostId:config.hostId,
  fabricPort:config.fabricPort,
  ...postgresAuthority(database),
  onClose:reason => console.log("Foxy Connect closed:", reason)
});
const port = await service.start(config.port, config.listen);
console.log("Foxy Connect listening on port", port);
function close() {
  service.close();
  void database.end();
}
database.on("error", close);
process.once("SIGINT", close);
process.once("SIGTERM", close);
