using Microsoft.EntityFrameworkCore;
using Microsoft.EntityFrameworkCore.Infrastructure;
using Npgsql;

namespace Irisqo.EntityFrameworkCore;

public static class IrisqoRepeatExtensions
{
    /// <summary>Saves the work of a delivery once: when the constraint <paramref name="key"/> is taken, a repeat saved
    /// it already, and the changes are dropped.</summary>
    public static async Task SaveChangesOnceAsync(this DbContext db, string key, CancellationToken ct = default)
    {
        try
        {
            await db.SaveChangesAsync(ct);
        }
        // only the key of the work: another unique key broken is a failure, not a repeat
        catch (DbUpdateException e) when (e.InnerException is PostgresException { SqlState: PostgresErrorCodes.UniqueViolation } pg
            && pg.ConstraintName == key)
        {
            db.ChangeTracker.Clear();
            db.GetService<ILoggerFactory>().CreateLogger(typeof(IrisqoRepeatExtensions))
                .LogInformation("A repeat: {Key} is taken, its changes are dropped", key);
        }
    }
}
