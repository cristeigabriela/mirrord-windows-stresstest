using System.Diagnostics;
using Microsoft.AspNetCore.Mvc;
using Npgsql;

namespace ShopApi.Controllers;

public sealed record NewOrder(string Item, int Qty, string Tag = "");

/// <summary>The database: insert and read orders, and a burst of parallel inserts from the pool.</summary>
[ApiController]
[Route("orders")]
public sealed class OrdersController(NpgsqlDataSource db, OrdersSchema schema) : ControllerBase
{
    [HttpPost]
    public async Task<IActionResult> Create(NewOrder order)
    {
        await schema.Ensure();
        var id = await Insert(order);
        return Ok(new { id, item = order.Item, qty = order.Qty });
    }

    [HttpGet("{id:long}")]
    public async Task<IActionResult> Get(long id)
    {
        await schema.Ensure();
        await using var command = db.CreateCommand("select item, qty from orders where id = $1");
        command.Parameters.Add(new NpgsqlParameter<long> { TypedValue = id });
        await using var reader = await command.ExecuteReaderAsync();
        if (!await reader.ReadAsync())
        {
            return NotFound(new { id });
        }
        return Ok(new { id, item = reader.GetString(0), qty = reader.GetInt32(1) });
    }

    /// <summary>
    /// `n` inserts at once, each on a connection borrowed from the pool, then a count of the rows
    /// with this tag. More inserts than idle connections makes the pool open new ones mid-burst.
    /// </summary>
    [HttpPost("burst")]
    public async Task<IActionResult> Burst([FromQuery] int n = 32, [FromQuery] string tag = "burst")
    {
        await schema.Ensure();
        var clock = Stopwatch.StartNew();
        var ids = await Task.WhenAll(Enumerable.Range(0, n).Select(i => Insert(new NewOrder($"item-{i}", i + 1, tag))));
        await using var count = db.CreateCommand("select count(*) from orders where tag = $1");
        count.Parameters.Add(new NpgsqlParameter<string> { TypedValue = tag });
        var counted = (long)(await count.ExecuteScalarAsync())!;
        return Ok(new { n, inserted = ids.Distinct().Count(), counted, ms = clock.ElapsedMilliseconds });
    }

    private async Task<long> Insert(NewOrder order)
    {
        await using var connection = await db.OpenConnectionAsync();
        await using var command = new NpgsqlCommand(
            "insert into orders (item, qty, tag) values ($1, $2, $3) returning id", connection);
        command.Parameters.Add(new NpgsqlParameter<string> { TypedValue = order.Item });
        command.Parameters.Add(new NpgsqlParameter<int> { TypedValue = order.Qty });
        command.Parameters.Add(new NpgsqlParameter<string> { TypedValue = order.Tag });
        return (long)(await command.ExecuteScalarAsync())!;
    }
}
