using Google.Cloud.Firestore;
using Microsoft.AspNetCore.Mvc;

namespace ShopApi.Controllers;

public sealed record DocBody(string Text);

/// <summary>
/// The document store, over gRPC on HTTP/2. Each route uses a different call shape: unary
/// get and set, a batched commit, a transaction, a server-streaming query, and a long-lived
/// listen stream.
/// </summary>
[ApiController]
[Route("docs")]
public sealed class DocsController(FirestoreDb docs) : ControllerBase
{
    private static readonly TimeSpan ListenDeadline = TimeSpan.FromSeconds(20);

    [HttpPut("{id}")]
    public async Task<IActionResult> Set(string id, DocBody body)
    {
        await docs.Collection("docs").Document(id).SetAsync(new Dictionary<string, object> { ["text"] = body.Text });
        return Ok(new { id, text = body.Text });
    }

    [HttpGet("{id}")]
    public async Task<IActionResult> Get(string id)
    {
        var snapshot = await docs.Collection("docs").Document(id).GetSnapshotAsync();
        return snapshot.Exists
            ? Ok(new { id, text = snapshot.GetValue<string>("text") })
            : NotFound(new { id });
    }

    /// <summary>
    /// A batch of `n` documents in one commit, a transaction that adds `n` to a counter, then a
    /// filtered, ordered query that must find the batch.
    /// </summary>
    [HttpPost("batch")]
    public async Task<IActionResult> Batch([FromQuery] int n = 6, [FromQuery] string tag = "batch")
    {
        var items = docs.Collection("items");
        var batch = docs.StartBatch();
        for (var i = 0; i < n; i++)
        {
            batch.Set(items.Document($"{tag}-{i}"), new Dictionary<string, object>
            {
                ["tag"] = tag,
                ["amount"] = (i + 1) * 10L,
            });
        }
        await batch.CommitAsync();

        var counter = docs.Collection("counters").Document(tag);
        var total = await docs.RunTransactionAsync(async transaction =>
        {
            var snapshot = await transaction.GetSnapshotAsync(counter);
            var current = snapshot.Exists ? snapshot.GetValue<long>("count") : 0L;
            transaction.Set(counter, new Dictionary<string, object> { ["count"] = current + n });
            return current + n;
        });

        var found = await items.WhereEqualTo("tag", tag).OrderByDescending("amount").GetSnapshotAsync();
        return Ok(new
        {
            written = n,
            counter = total,
            queried = found.Count,
            top = found.Count > 0 ? found.Documents[0].GetValue<long>("amount") : -1,
        });
    }

    /// <summary>
    /// Opens a listen stream on a fresh collection, writes `n` documents, and waits until a
    /// snapshot on the stream holds all of them.
    /// </summary>
    [HttpPost("listen")]
    public async Task<IActionResult> Listen([FromQuery] int n = 3, [FromQuery] string tag = "listen")
    {
        var collection = docs.Collection($"stream-{tag}");
        var snapshots = 0;
        var allSeen = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var listener = collection.Listen(snapshot =>
        {
            Interlocked.Increment(ref snapshots);
            if (snapshot.Count >= n)
            {
                allSeen.TrySetResult();
            }
        });
        try
        {
            for (var i = 0; i < n; i++)
            {
                await collection.Document($"d{i}").SetAsync(new Dictionary<string, object> { ["i"] = i });
            }
            var seen = await Task.WhenAny(allSeen.Task, Task.Delay(ListenDeadline)) == allSeen.Task;
            return Ok(new { written = n, snapshots, seenAll = seen });
        }
        finally
        {
            await listener.StopAsync();
        }
    }
}
