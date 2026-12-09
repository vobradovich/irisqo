using System.Text.Json;
using Irisqo.Client;
using Microsoft.EntityFrameworkCore;

namespace Irisqo.EntityFrameworkCore;

public static class IrisqoDbContextExtensions
{
    /// <summary>Queues the job with <c>irisqo.enqueue_v1</c> in the current transaction: a rollback takes it with
    /// it. Needs the schema of irisqo in this database.</summary>
    public static async Task<long> EnqueueIrisqoAsync(this DbContext db, IrisqoJob job, CancellationToken ct = default)
    {
        // outside a transaction the job commits on its own, whatever happens to the work
        if (db.Database.CurrentTransaction is null)
            throw new InvalidOperationException("Begin a transaction first: db.Database.BeginTransactionAsync().");

        var json = JsonSerializer.Serialize(job, IrisqoJson.Options);
        return await db.Database
            .SqlQuery<long>($"SELECT irisqo.enqueue_v1({json}::jsonb) AS \"Value\"")
            .SingleAsync(ct);
    }
}
