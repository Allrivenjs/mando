"""Un servidor local que contesta como la API de mensajes de Anthropic, para ver
a Claude Code de verdad conversando dentro de un panel sin cuenta ni cupo:
primer turno, texto y una herramienta; con el resultado, una respuesta larga;
después, respuestas cortas. Solo escucha en 127.0.0.1.

Uso, a mano (las pruebas automáticas no ejecutan agentes):

    python3 -I charla_claude.py <archivo-para-el-puerto> <registro.jsonl> [pasos] [puerto]

`pasos` es cuántas herramientas seguidas pide por cada mensaje antes de la
respuesta larga (1 si no se dice): con 40 o más sirve de sesión larga.

y a Claude Code, con HOME y CLAUDE_CONFIG_DIR en una carpeta temporal:

    ANTHROPIC_BASE_URL=http://127.0.0.1:<puerto> ANTHROPIC_AUTH_TOKEN=prueba-local
"""
import json, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT_FILE, LOG = sys.argv[1], sys.argv[2]
STEPS = int(sys.argv[3]) if len(sys.argv) > 3 else 1
# Solo lectura, para que ningún agente pida permiso.
COMMANDS = ["seq 1 300", "ls -la", "cat muestra.txt", "date +%s", "wc -l muestra.txt", "pwd"]
lock = threading.Lock()


def log(**entry):
    with lock, open(LOG, "a") as fh:
        fh.write(json.dumps(entry, ensure_ascii=False)[:1500] + "\n")


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return " ".join(block.get("text", "") for block in content or [] if block.get("type") == "text")


def plan(body):
    """Qué contestar: lista de bloques y motivo de parada."""
    messages = body.get("messages") or []
    tools = [tool.get("name") for tool in body.get("tools") or []]
    last = messages[-1] if messages else {}
    blocks = last.get("content") if isinstance(last.get("content"), list) else []
    if "Bash" not in tools:
        return [("text", "Sesión de prueba")], "end_turn"
    if any(block.get("type") == "tool_result" for block in blocks):
        lines = "\n".join(f"- renglón {n:03d} de la respuesta larga" for n in range(1, 121))
        answer = f"## Resultado\n\nLa herramienta devolvió tres renglones.\n\n{lines}\n\n```rust\nfn main() {{\n    println!(\"hola\");\n}}\n```\n\n**Fin de la respuesta larga.**"
        return [("text", answer)], "end_turn"
    if not any(message.get("role") == "assistant" for message in messages):
        command = {"command": "printf 'uno\\ndos\\ntres\\n'", "description": "Lista de prueba"}
        return [("text", "Voy a mirar la carpeta con una herramienta."), ("tool", command)], "tool_use"
    return [("text", f"Sigo donde lo dejé (mensaje {len(messages)})." )], "end_turn"


def results(messages):
    """Cuántas herramientas devolvieron su resultado desde el último mensaje de la persona."""
    done = 0
    for message in reversed(messages):
        blocks = message.get("content") if isinstance(message.get("content"), list) else []
        answers = sum(1 for block in blocks if block.get("type") == "tool_result")
        if message.get("role") == "user" and not answers:
            break
        done += answers
    return done


def long_plan(body):
    """Con varios pasos: por cada mensaje, una herramienta tras otra y, al final, la respuesta larga."""
    done = results(body.get("messages") or [])
    tools = [tool.get("name") for tool in body.get("tools") or []]
    if "Bash" not in tools or done >= STEPS:
        return plan(body)
    command = {"command": COMMANDS[done % len(COMMANDS)], "description": f"Paso {done + 1}"}
    return [("text", f"Paso {done + 1} de {STEPS}."), ("tool", command)], "tool_use"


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
        log(get=self.path)
        self.reply(404, {"type": "error", "error": {"type": "not_found_error", "message": "prueba local"}})

    def do_POST(self):
        size = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(size)
        try:
            body = json.loads(raw or b"{}")
        except ValueError:
            body = {}
        if "/v1/messages" not in self.path:
            log(post=self.path, bytes=size)
            return self.reply(404, {"type": "error", "error": {"type": "not_found_error", "message": "prueba local"}})
        if "count_tokens" in self.path:
            return self.reply(200, {"input_tokens": 1000})
        blocks, stop = long_plan(body) if STEPS > 1 else plan(body)
        messages = body.get("messages") or []
        log(post=self.path, model=body.get("model"), stream=body.get("stream"), messages=len(messages),
            tools=len(body.get("tools") or []), last=text_of(messages[-1])[-160:] if messages else "", answer=[kind for kind, _ in blocks], stop=stop)
        model = body.get("model") or "claude-prueba"
        usage = {"input_tokens": 1200, "output_tokens": 1, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
        if not body.get("stream"):
            content = [{"type": "text", "text": value} if kind == "text" else {"type": "tool_use", "id": "toolu_prueba1", "name": "Bash", "input": value} for kind, value in blocks]
            return self.reply(200, {"id": "msg_prueba", "type": "message", "role": "assistant", "model": model, "content": content,
                                    "stop_reason": stop, "stop_sequence": None, "usage": dict(usage, output_tokens=40)})
        self.send_response(200)
        self.send_header("content-type", "text/event-stream; charset=utf-8")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()

        def send(event, data):
            self.wfile.write(f"event: {event}\ndata: {json.dumps(dict(data, type=event))}\n\n".encode())
            self.wfile.flush()

        try:
            send("message_start", {"message": {"id": f"msg_prueba{int(time.time() * 1000)}", "type": "message", "role": "assistant", "model": model,
                                               "content": [], "stop_reason": None, "stop_sequence": None, "usage": usage}})
            for index, (kind, value) in enumerate(blocks):
                if kind == "text":
                    send("content_block_start", {"index": index, "content_block": {"type": "text", "text": ""}})
                    step = max(24, len(value) // 60)
                    for at in range(0, len(value), step):
                        send("content_block_delta", {"index": index, "delta": {"type": "text_delta", "text": value[at:at + step]}})
                        time.sleep(0.03)
                else:
                    send("content_block_start", {"index": index, "content_block": {"type": "tool_use", "id": f"toolu_prueba{int(time.time() * 1000)}", "name": "Bash", "input": {}}})
                    send("content_block_delta", {"index": index, "delta": {"type": "input_json_delta", "partial_json": json.dumps(value)}})
                send("content_block_stop", {"index": index})
            send("message_delta", {"delta": {"stop_reason": stop, "stop_sequence": None}, "usage": {"output_tokens": 300}})
            send("message_stop", {})
        except (BrokenPipeError, ConnectionResetError):
            pass
        self.close_connection = True


server = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[4]) if len(sys.argv) > 4 else 0), Handler)
with open(PORT_FILE, "w") as fh:
    fh.write(str(server.server_address[1]))
server.serve_forever()
