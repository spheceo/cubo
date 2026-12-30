import { titleHref, type WatchLaterItem } from '@cubo/core';
import { MediaCard } from '@cubo/ui';
import { Link } from '@/components/link';
import { asMediaSummary } from '@/lib/format';

export function WatchLaterList({ items, className = 'mt-8' }: { items: WatchLaterItem[]; className?: string }) {
  if (items.length === 0) return null;

  return (
    <section className={className}>
      <h2 className="text-2xl font-semibold">Watch Later</h2>
      <div className="mt-4 grid grid-cols-2 gap-4 sm:grid-cols-3 md:grid-cols-4 lg:grid-cols-6 xl:grid-cols-8">
        {items.slice(0, 8).map((item) => {
          const summary = asMediaSummary(item);
          return (
            <MediaCard
              key={item.key}
              item={summary}
              href={item.detailHref || titleHref(summary)}
              linkComponent={Link}
              className="w-full"
            />
          );
        })}
      </div>
    </section>
  );
}
