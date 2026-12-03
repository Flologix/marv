# Marv's Python driver (marv_tools::python::kernel): one interpreter for a session, run with `python -c` inside the
# same sandbox as bash. It speaks line-delimited JSON on the stdin and stdout it was started with; everything the
# code prints (Python's own output, C extensions', child processes') goes to a capture file instead, so nothing the
# code does can break the protocol. A reader thread takes the requests, so an interrupt reaches a run in progress.
#
# argv: [figure folder or "", capture file or ""]. Both are Marv's state folder as the sandbox sees it.
import sys

# `python -c` puts the working folder (the project) first on sys.path: the driver's own imports must not pick up a
# project file named json.py. It goes back afterwards, so the code it runs imports project modules as usual.
_cwd_entry = sys.path.pop(0) if sys.path and sys.path[0] in ("", ".") else None

import ast
import io
import json
import linecache
import os
import queue
import signal
import tempfile
import threading
import traceback
import types
import warnings

MAX_OUTPUT = 2_000_000
MAX_REPR = 20_000
FIGURE_NAME = "figure-{}.png"

# No display in a sandbox: matplotlib draws off-screen, and plt.show() says nothing.
os.environ["MPLBACKEND"] = "Agg"
warnings.filterwarnings("ignore", message=".*non-interactive.*")


def main():
    fig_dir = sys.argv[1] if len(sys.argv) > 1 and sys.argv[1] else None
    capture_path = sys.argv[2] if len(sys.argv) > 2 and sys.argv[2] else None

    proto_in = os.fdopen(os.dup(0), "rb")
    proto_out = os.fdopen(os.dup(1), "w", encoding="utf-8", buffering=1)
    null = os.open(os.devnull, os.O_RDONLY)
    os.dup2(null, 0)
    os.close(null)
    if capture_path:
        capture = open(capture_path, "w+b")
    else:
        capture = tempfile.TemporaryFile()
    os.dup2(capture.fileno(), 1)
    os.dup2(capture.fileno(), 2)
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.reconfigure(errors="backslashreplace")
        except (AttributeError, ValueError):
            pass

    def send(message):
        proto_out.write(json.dumps(message) + "\n")
        proto_out.flush()

    module = types.ModuleType("__main__")
    module.__dict__["__builtins__"] = __builtins__
    sys.modules["__main__"] = module
    namespace = module.__dict__
    if _cwd_entry is not None:
        sys.path.insert(0, _cwd_entry)

    signal.signal(signal.SIGINT, signal.default_int_handler)
    main_thread = threading.get_ident()
    busy = threading.Event()
    requests = queue.Queue()

    def reader():
        for line in proto_in:
            try:
                message = json.loads(line)
            except ValueError:
                continue
            if message.get("op") == "interrupt":
                # To the main thread itself: a signal elsewhere wouldn't wake a sleep or a blocking read.
                if busy.is_set():
                    signal.pthread_kill(main_thread, signal.SIGINT)
            else:
                requests.put(message)
        requests.put(None)

    threading.Thread(target=reader, daemon=True).start()

    import importlib.util

    def installed(name):
        try:
            return importlib.util.find_spec(name) is not None
        except (ImportError, ValueError):
            return False

    send({
        "ready": True,
        "version": sys.version.split()[0],
        "executable": sys.executable,
        "missing": [name for name in ("numpy", "pandas", "matplotlib") if not installed(name)],
    })

    cells = 0
    while True:
        try:
            request = requests.get()
        except KeyboardInterrupt:
            continue
        if request is None:
            return
        op = request.get("op")
        reply = {"id": request.get("id")}
        if op == "run":
            cells += 1
            reply.update(run(request.get("code", ""), cells, namespace, busy, capture))
            figures, skipped = save_figures(fig_dir, int(request.get("first_figure", 1)))
            reply["figures"] = figures
            reply["figures_skipped"] = skipped
        elif op == "vars":
            reply["output"] = describe(namespace)
        else:
            reply["error"] = "unknown op: {!r}".format(op)
        send(reply)


def run(code, cell, namespace, busy, capture):
    filename = "<cell {}>".format(cell)
    linecache.cache[filename] = (len(code), None, code.splitlines(True), filename)
    for stream in (sys.stdout, sys.stderr):
        stream.flush()
    capture.seek(0)
    capture.truncate()
    result = {"result": None, "error": None, "missing": None, "interrupted": False}
    busy.set()
    try:
        try:
            tree = ast.parse(code, filename, "exec")
            last = None
            if tree.body and isinstance(tree.body[-1], ast.Expr):
                last = ast.Expression(tree.body.pop().value)
            exec(compile(tree, filename, "exec"), namespace)
            if last is not None:
                value = eval(compile(last, filename, "eval"), namespace)
                if value is not None:
                    namespace["_"] = value
                    result["result"] = cut(safe_repr(value), MAX_REPR)
        finally:
            busy.clear()
    except KeyboardInterrupt:
        result["interrupted"] = True
        result["error"] = "KeyboardInterrupt"
    except SystemExit as exit:
        result["error"] = "SystemExit({!r}): the code called exit(); the interpreter keeps running.".format(exit.code)
    except BaseException as error:
        result["error"] = trimmed_traceback(error)
        if isinstance(error, ModuleNotFoundError) and error.name:
            result["missing"] = error.name.split(".")[0]
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except Exception:
            pass
    result["output"] = read_capture(capture)
    return result


def safe_repr(value):
    try:
        return repr(value)
    except Exception as error:
        return "<repr failed: {}: {}>".format(type(error).__name__, error)


def cut(text, limit):
    if len(text) <= limit:
        return text
    return text[:limit] + "\n[… {} more characters]".format(len(text) - limit)


def read_capture(capture):
    fd = capture.fileno()
    size = os.fstat(fd).st_size
    if size <= MAX_OUTPUT:
        data = os.pread(fd, size, 0)
    else:
        half = MAX_OUTPUT // 2
        data = (os.pread(fd, half, 0) + "\n[… {} bytes left out …]\n".format(size - 2 * half).encode()
                + os.pread(fd, half, size - half))
    return data.decode("utf-8", "replace")


def trimmed_traceback(error):
    """The traceback from the first frame of the code that ran (the driver's frames go), with a deep library stack
    cut in the middle."""
    te = traceback.TracebackException.from_exception(error)
    stack = list(te.stack)
    first = next((i for i, frame in enumerate(stack) if frame.filename.startswith("<cell ")), len(stack))
    stack = stack[first:]
    left_out = 0
    if len(stack) > 10:
        left_out = len(stack) - 8
        stack = stack[:2] + stack[-6:]
    te.stack = traceback.StackSummary.from_list(stack)
    text = "".join(te.format())
    if left_out:
        text = text.replace(
            "Traceback (most recent call last):\n",
            "Traceback (most recent call last; {} frames in the middle left out):\n".format(left_out),
            1,
        )
    return cut(text, MAX_REPR)


def save_figures(fig_dir, first):
    plt = sys.modules.get("matplotlib.pyplot")
    if plt is None:
        return [], 0
    saved, skipped = [], 0
    try:
        numbers = plt.get_fignums()
    except Exception:
        return [], 0
    for number in numbers:
        if fig_dir is None:
            skipped += 1
            continue
        name = FIGURE_NAME.format(first + len(saved))
        try:
            plt.figure(number).savefig(os.path.join(fig_dir, name), format="png", dpi=100, bbox_inches="tight")
            saved.append(name)
        except Exception:
            skipped += 1
    try:
        plt.close("all")
    except Exception:
        pass
    return saved, skipped


def describe(namespace):
    rows, modules = [], []
    for name in sorted(namespace):
        if name.startswith("_"):
            continue
        value = namespace[name]
        if isinstance(value, types.ModuleType):
            modules.append(name if value.__name__ == name else "{} ({})".format(name, value.__name__))
            continue
        rows.append("- " + describe_one(name, value))
    lines = rows or ["Nothing is defined yet."]
    if modules:
        lines.append("Modules: " + ", ".join(modules))
    return "\n".join(lines)


def describe_one(name, value):
    kind = type(value)
    type_name = kind.__qualname__ if kind.__module__ == "builtins" else "{}.{}".format(kind.__module__.split(".")[0], kind.__qualname__)
    parts = ["{}: {}".format(name, type_name)]
    try:
        shape = getattr(value, "shape", None)
        if isinstance(shape, tuple):
            parts.append("shape " + "×".join(str(n) for n in shape))
        elif isinstance(value, (str, bytes, list, tuple, dict, set, frozenset)):
            parts.append("len {}".format(len(value)))
        columns = getattr(value, "columns", None)
        if columns is not None and not callable(columns):
            names = [str(c) for c in list(columns)[:20]]
            more = len(columns) - len(names)
            parts.append("columns: " + ", ".join(names) + (" … +{}".format(more) if more > 0 else ""))
        elif isinstance(value, (int, float, complex, bool, str, bytes)) or value is None:
            parts.append("= " + cut(safe_repr(value), 80).split("\n")[0])
    except Exception:
        pass
    return ", ".join(parts)


main()
