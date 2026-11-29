function handle(request) {
    return {
        status: 200,
        headers: [
            { name: "Content-Type", value: "text/plain; charset=utf-8" },
            { name: "X-Script-Language", value: "javascript" },
        ],
        body: `hello ${request.method} ${request.uri}\n`,
    };
}
