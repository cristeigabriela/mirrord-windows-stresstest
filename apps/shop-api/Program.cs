// shop-api: a small web API that keeps its state in three backends, the way a typical service
// does. A cache (Redis), a database (Postgres) and a document store (the Firestore emulator).
//
// Every setting comes from the environment. Under mirrord, that's the target pod's environment,
// so the connection strings name in-cluster services that resolve only through mirrord's remote
// DNS and outgoing traffic. appsettings.json holds localhost defaults only.

using Microsoft.AspNetCore.Diagnostics;
using ShopApi;

var builder = WebApplication.CreateBuilder(args);
builder.Services.AddControllers();
builder.Services.AddBackends(builder.Configuration);
builder.Services.AddSingleton<IncomingLog>();

var app = builder.Build();

// A failed backend call answers 500 with the exception's type and message, so the driver can
// say what broke instead of "500".
app.UseExceptionHandler(errors => errors.Run(async context =>
{
    var error = context.Features.Get<IExceptionHandlerFeature>()?.Error;
    context.Response.StatusCode = StatusCodes.Status500InternalServerError;
    await context.Response.WriteAsJsonAsync(new { error = Describe(error) });
}));

app.MapControllers();

// Backend-free, so it answers as soon as Kestrel listens.
app.MapGet("/health", (IConfiguration config) => Results.Ok(new
{
    status = "ok",
    // Set in every pod. mirrord copies the target's environment, so it shows mirrord ran this.
    underMirrord = Environment.GetEnvironmentVariable("KUBERNETES_SERVICE_HOST") is not null,
    // A sample secret from the pod's environment; only its length leaves the process.
    apiKeyLength = config["Shop:ApiKey"]?.Length ?? -1,
}));

// The driver stops the app through here first, so it exits 0 and shuts down cleanly.
app.MapPost("/shutdown", (IHostApplicationLifetime lifetime) =>
{
    lifetime.StopApplication();
    return Results.Accepted();
});

// How many requests reached the fallback below with this exact path.
app.MapGet("/incoming/{path}", (string path, IncomingLog log) => Results.Ok(new { path, count = log.Count(path) }));

// Anything no route claims: a request mirrord stole from the target's port. The answer names the
// path, so the sender can tell it came from this process and not from the pod.
app.MapFallback((HttpContext context, IncomingLog log) =>
{
    var path = context.Request.Path.Value?.TrimStart('/') ?? "";
    log.Record(path);
    return Results.Text($"stolen:{path}\n");
});

app.Run();

static string Describe(Exception? error)
{
    if (error is null)
    {
        return "unknown error";
    }
    var parts = new List<string>();
    for (var e = error; e is not null; e = e.InnerException)
    {
        parts.Add($"{e.GetType().Name}: {e.Message}");
    }
    return string.Join(" | ", parts);
}
