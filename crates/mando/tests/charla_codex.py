"""Un servidor local que contesta como la API «responses», para ver a Codex de
verdad conversando dentro de un panel sin cuenta ni cupo. Solo 127.0.0.1.

Uso, a mano (las pruebas automáticas no ejecutan agentes):

    python3 -I charla_codex.py <archivo-para-el-puerto> <registro.jsonl> [pasos] [puerto]

`pasos` es cuántas herramientas seguidas pide por cada mensaje antes de la
respuesta larga (1 si no se dice): con 40 o más sirve de sesión larga.

y a Codex, con HOME y CODEX_HOME en una carpeta temporal, este `config.toml`:

    model = "gpt-5"
    model_provider = "prueba"
    [model_providers.prueba]
    name = "prueba"
    base_url = "http://127.0.0.1:<puerto>/v1"
    wire_api = "responses"

Al terminar, Codex deja corriendo `codex app-server` desde esa carpeta: se
cierra por su pid, mirando que su ejecutable esté dentro de la carpeta.
"""
import json, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT_FILE, LOG = sys.argv[1], sys.argv[2]
STEPS = int(sys.argv[3]) if len(sys.argv) > 3 else 1
# Solo lectura, para que ningún agente pida permiso.
COMMANDS = ["seq 1 300", "ls -la", "cat muestra.txt", "date +%s", "wc -l muestra.txt", "pwd"]
lock = threading.Lock()
PRINTF = "printf 'uno\\ndos\\ntres\\n'"
OUTPUTS = ("function_call_output", "custom_tool_call_output", "local_shell_call_output")


def log(**entry):
    with lock, open(LOG, "a") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False)[:2500] + "\n")


def tool_call(names, command=PRINTF):
    if "exec_command" in names:
        return "exec_command", {"cmd": command}
    if "shell_command" in names:
        return "shell_command", {"command": command}
    if "shell" in names:
        return "shell", {"command": ["bash", "-lc", command]}
    return None


def plan(body):
    items = body.get("input") if isinstance(body.get("input"), list) else []
    names = [tool.get("name") or tool.get("type") for tool in body.get("tools") or []]
    kinds = [item.get("type") for item in items]
    last = items[-1] if items else {}
    # Las que devolvieron su resultado desde el último mensaje de la persona.
    done = 0
    for item in reversed(items):
        if item.get("type") == "message" and item.get("role") == "user":
            break
        done += item.get("type") in OUTPUTS
    if last.get("type") in OUTPUTS and done < STEPS and tool_call(names):
        return [("text", f"Paso {done + 1} de {STEPS}."), ("call", tool_call(names, COMMANDS[done % len(COMMANDS)]))]
    if last.get("type") in OUTPUTS:
        lines = "\n".join(f"- renglón {n:03d} de la respuesta larga" for n in range(1, 121))
        return [("text", f"## Resultado\n\nLa herramienta devolvió tres renglones.\n\n{lines}\n\n```rust\nfn main() {{\n    println!(\"hola\");\n}}\n```\n\n**Fin de la respuesta larga.**")]
    said = any(item.get("type") == "message" and item.get("role") == "assistant" for item in items)
    call = tool_call(names)
    if (STEPS > 1 or not said) and call and last.get("type") == "message" and last.get("role") == "user":
        return [("text", f"Paso 1 de {STEPS}." if STEPS > 1 else "Voy a mirar la carpeta con una herramienta."), ("call", call)]
    if not said and call and "function_call" not in kinds:
        return [("text", "Voy a mirar la carpeta con una herramienta."), ("call", call)]
    return [("text", f"Sigo donde lo dejé (elementos {len(items)}).")]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def reply(self, status, payload):
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("connection", "close")
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        log(get=self.path, upgrade=self.headers.get("upgrade"))
        self.reply(404, {"error": {"message": "prueba local", "type": "not_found"}})

    def do_POST(self):
        size = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(size)
        try:
            body = json.loads(raw or b"{}")
        except ValueError:
            body = {}
        if not self.path.rstrip("/").endswith("/responses"):
            log(post=self.path, bytes=size)
            return self.reply(404, {"error": {"message": "prueba local", "type": "not_found"}})
        blocks = plan(body)
        items = body.get("input") if isinstance(body.get("input"), list) else []
        log(post=self.path, model=body.get("model"), stream=body.get("stream"), items=[item.get("type") for item in items][-8:],
            tools=[tool.get("name") or tool.get("type") for tool in body.get("tools") or []], answer=[kind for kind, _ in blocks])
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        rid = f"resp_prueba{int(time.time() * 1000)}"

        def send(kind, data):
            self.wfile.write(f"event: {kind}\ndata: {json.dumps(dict(data, type=kind))}\n\n".encode())
            self.wfile.flush()

        try:
            send("response.created", {"response": {"id": rid, "object": "response", "status": "in_progress", "model": body.get("model"), "output": []}})
            for index, (kind, value) in enumerate(blocks):
                if kind == "text":
                    mid = f"msg_prueba{index}{int(time.time() * 1000)}"
                    send("response.output_item.added", {"output_index": index, "item": {"type": "message", "id": mid, "role": "assistant", "status": "in_progress", "content": []}})
                    step = max(24, len(value) // 60)
                    for at in range(0, len(value), step):
                        send("response.output_text.delta", {"item_id": mid, "output_index": index, "content_index": 0, "delta": value[at:at + step]})
                        time.sleep(0.03)
                    send("response.output_item.done", {"output_index": index, "item": {"type": "message", "id": mid, "role": "assistant", "status": "completed",
                                                                                         "content": [{"type": "output_text", "text": value, "annotations": []}]}})
                else:
                    name, arguments = value
                    item = {"type": "function_call", "id": f"fc_prueba{int(time.time() * 1000)}", "call_id": f"call_prueba{int(time.time() * 1000)}",
                            "name": name, "arguments": json.dumps(arguments), "status": "completed"}
                    send("response.output_item.added", {"output_index": index, "item": dict(item, arguments="", status="in_progress")})
                    send("response.output_item.done", {"output_index": index, "item": item})
            send("response.completed", {"response": {"id": rid, "object": "response", "status": "completed", "model": body.get("model"), "output": [],
                                                      "usage": {"input_tokens": 1200, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 300,
                                                                "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 1500}}})
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.close_connection = True


server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[4]) if len(sys.argv) > 4 else 0), Handler)
with open(PORT_FILE, "w") as fh:
    fh.write(str(server.server_address[1]))
server.serve_forever()
