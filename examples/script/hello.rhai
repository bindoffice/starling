fn handle(request) {
    #{
        status: 200,
        headers: [
            #{ name: "Content-Type", value: "text/plain; charset=utf-8" },
            #{ name: "X-Script-Language", value: "rhai" },
        ],
        body: "hello " + request.method + " " + request.uri + "\n",
    }
}
